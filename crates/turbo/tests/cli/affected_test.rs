#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{git, run_turbo, run_turbo_with_env, setup, turbo_output_filters};

fn setup_affected(dir: &std::path::Path) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();
    git(dir, &["checkout", "-b", "my-branch"]);
}

fn setup_berry_catalog_affected(dir: &Path) {
    fs::create_dir_all(dir.join("packages/pkg-a")).unwrap();
    fs::create_dir_all(dir.join("packages/pkg-b")).unwrap();

    fs::write(
        dir.join("package.json"),
        r#"{
  "name": "root",
  "private": true,
  "packageManager": "yarn@4.12.0",
  "workspaces": ["packages/*"],
  "dependencies": {
    "lodash": "catalog:"
  }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{"tasks":{}}
"#,
    )
    .unwrap();
    fs::write(
        dir.join(".yarnrc.yml"),
        "nodeLinker: node-modules\ncatalog:\n  chalk: ^5.3.0\n  lodash: ^4.17.21\n",
    )
    .unwrap();
    fs::write(
        dir.join("packages/pkg-a/package.json"),
        r#"{
  "name": "pkg-a",
  "version": "1.0.0"
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("packages/pkg-b/package.json"),
        r#"{
  "name": "pkg-b",
  "version": "1.0.0",
  "dependencies": {
    "chalk": "catalog:"
  }
}
"#,
    )
    .unwrap();
    fs::write(dir.join("yarn.lock"), berry_catalog_lockfile(false)).unwrap();

    git(dir, &["init", "--quiet", "--initial-branch=main"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    git(dir, &["add", "."]);
    git(
        dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Initial",
            "--quiet",
        ],
    );
    git(dir, &["checkout", "-b", "my-branch"]);
}

fn berry_catalog_lockfile(include_pkg_a_dependency: bool) -> String {
    let pkg_a_dependencies = if include_pkg_a_dependency {
        "  dependencies:\n    is-odd: 3.0.1\n"
    } else {
        ""
    };
    let is_odd_entries = if include_pkg_a_dependency {
        r#"
"is-number@npm:^6.0.0":
  version: 6.0.0
  resolution: "is-number@npm:6.0.0"
  checksum: abc123
  languageName: node
  linkType: hard

"is-odd@npm:3.0.1":
  version: 3.0.1
  resolution: "is-odd@npm:3.0.1"
  dependencies:
    is-number: ^6.0.0
  checksum: abc123
  languageName: node
  linkType: hard
"#
    } else {
        ""
    };

    format!(
        r#"__metadata:
  version: 8
  cacheKey: 10

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    lodash: "catalog:"
  languageName: unknown
  linkType: soft

"pkg-a@workspace:packages/pkg-a":
  version: 0.0.0-use.local
  resolution: "pkg-a@workspace:packages/pkg-a"
{pkg_a_dependencies}  languageName: unknown
  linkType: soft

"pkg-b@workspace:packages/pkg-b":
  version: 0.0.0-use.local
  resolution: "pkg-b@workspace:packages/pkg-b"
  dependencies:
    chalk: "catalog:"
  languageName: unknown
  linkType: soft

"chalk@npm:^5.3.0":
  version: 5.3.0
  resolution: "chalk@npm:5.3.0"
  checksum: abc123
  languageName: node
  linkType: hard

"lodash@npm:^4.17.21":
  version: 4.17.21
  resolution: "lodash@npm:4.17.21"
  checksum: abc123
  languageName: node
  linkType: hard
{is_odd_entries}"#,
    )
}

#[test]
fn test_nothing_affected_on_new_branch() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    let output = run_turbo(tempdir.path(), &["ls", "--affected"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("0 no packages"),
        "nothing should be affected: {stdout}"
    );
}

#[test]
fn test_affected_run_with_file_change() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--affected", "--log-order", "grouped"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Packages in scope: my-app"));
    assert!(stdout.contains("1 successful, 1 total"));
}

#[test]
fn test_affected_ls_with_file_change() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();

    let output = run_turbo(tempdir.path(), &["ls", "--affected"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 package"));
    assert!(stdout.contains("my-app"));
}

#[test]
fn test_affected_query_file_changed() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedPackages { items { name reason { __typename } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "my-app");
    assert_eq!(items[0]["reason"]["__typename"], "FileChanged");
}

#[test]
fn test_affected_dependency_changed() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("packages/util/new.js"), "hello world").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedPackages { items { name reason { __typename } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = items.iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"util"));
    assert!(names.contains(&"my-app"));

    let util_item = items.iter().find(|i| i["name"] == "util").unwrap();
    assert_eq!(util_item["reason"]["__typename"], "FileChanged");
    let app_item = items.iter().find(|i| i["name"] == "my-app").unwrap();
    assert_eq!(app_item["reason"]["__typename"], "DependencyChanged");
}

#[test]
fn test_affected_berry_catalog_lockfile_change_does_not_affect_unchanged_workspace() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_berry_catalog_affected(tempdir.path());

    fs::write(
        tempdir.path().join("packages/pkg-a/package.json"),
        r#"{
  "name": "pkg-a",
  "version": "1.0.0",
  "dependencies": {
    "is-odd": "3.0.1"
  }
}
"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join("yarn.lock"),
        berry_catalog_lockfile(true),
    )
    .unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "add pkg-a dependency",
            "--quiet",
        ],
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            r#"query {
  affectedPackages(base: "HEAD~1", head: "HEAD") {
    items {
      name
      reason {
        __typename
        ... on LockfileChanged {
          added { items { name } }
          removed { items { name } }
        }
      }
    }
  }
}"#,
        ],
    );

    assert!(
        output.status.success(),
        "query should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = items.iter().map(|i| i["name"].as_str().unwrap()).collect();
    let workspace_names: Vec<&str> = names.iter().copied().filter(|name| *name != "//").collect();

    assert_eq!(
        workspace_names,
        vec!["pkg-a"],
        "unexpected affected packages: {items:?}"
    );
    let pkg_a = items.iter().find(|i| i["name"] == "pkg-a").unwrap();
    assert_eq!(pkg_a["reason"]["__typename"], "LockfileChanged");
}

#[test]
fn test_affected_committed_change() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    let pkg_path = tempdir.path().join("apps/my-app/package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["description"] = serde_json::Value::String("foo".to_string());
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();

    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);

    let output = run_turbo(tempdir.path(), &["ls", "--affected"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("my-app"));
}

#[test]
fn test_affected_scm_base_override() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);

    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--affected", "--log-order", "grouped"],
        &[("TURBO_SCM_BASE", "HEAD")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("0 successful, 0 total"),
        "SCM_BASE=HEAD should show no changes: {stdout}"
    );
}

#[test]
fn test_affected_scm_head_override() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);

    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--affected", "--log-order", "grouped"],
        &[("TURBO_SCM_HEAD", "main")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("0 successful, 0 total"),
        "SCM_HEAD=main should show no changes: {stdout}"
    );
}

#[test]
fn test_affected_query_reads_resolved_scm_refs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);

    let output = run_turbo(tempdir.path(), &["query", "affected", "--packages"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1, "{json}");

    // `scmBase` in the local configuration is the same source `turbo run
    // --affected` reads, so a base of HEAD sees no change.
    fs::create_dir_all(tempdir.path().join(".turbo")).unwrap();
    fs::write(
        tempdir.path().join(".turbo/config.json"),
        r#"{"scmBase":"HEAD"}"#,
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["query", "affected", "--packages"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 0, "{json}");

    // `--base` overrides the resolved ref.
    let output = run_turbo(
        tempdir.path(),
        &["query", "affected", "--packages", "--base", "main"],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1, "{json}");
}

#[test]
fn test_affected_merge_base_diverged() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    let pkg_path = tempdir.path().join("apps/my-app/package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["description"] = serde_json::Value::String("foo".to_string());
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);

    git(tempdir.path(), &["checkout", "main", "--quiet"]);
    let index_path = tempdir.path().join("packages/util/index.js");
    let mut idx = fs::read_to_string(&index_path).unwrap_or_default();
    idx.push_str("\nfoo");
    fs::write(&index_path, idx).unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "add foo", "--quiet"]);
    git(tempdir.path(), &["checkout", "my-branch", "--quiet"]);

    let output = run_turbo(tempdir.path(), &["ls", "--affected"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("my-app"));
    assert!(
        !stdout.contains("util"),
        "util changed on main, not branch: {stdout}"
    );
}

#[test]
fn test_filter_merge_base_range_with_filter_using_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let turbo_json_path = tempdir.path().join("turbo.json");
    let turbo_json = fs::read_to_string(&turbo_json_path).unwrap();
    let turbo_json = turbo_json.replacen(
        "{\n",
        "{\n  \"futureFlags\": { \"filterUsingTasks\": true },\n",
        1,
    );
    fs::write(&turbo_json_path, turbo_json).unwrap();
    git(tempdir.path(), &["add", "turbo.json"]);
    git(
        tempdir.path(),
        &["commit", "-m", "configure future flags", "--quiet"],
    );
    git(tempdir.path(), &["checkout", "-b", "my-branch", "--quiet"]);

    let pkg_path = tempdir.path().join("apps/my-app/package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["description"] = serde_json::Value::String("foo".to_string());
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change my-app", "--quiet"],
    );

    git(tempdir.path(), &["checkout", "main", "--quiet"]);
    let index_path = tempdir.path().join("packages/util/index.js");
    let mut idx = fs::read_to_string(&index_path).unwrap_or_default();
    idx.push_str("\nfoo");
    fs::write(&index_path, idx).unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change util on main", "--quiet"],
    );
    git(tempdir.path(), &["checkout", "my-branch", "--quiet"]);

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=[main...HEAD]", "--dry=json"],
    );
    assert!(
        output.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks: std::collections::HashSet<String> = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect();

    assert!(tasks.contains("my-app#build"), "{tasks:?}");
    assert!(
        !tasks.contains("util#build"),
        "util changed on main after the branch point, a merge-base range must not select it: \
         {tasks:?}"
    );
}

// ── affectedTasks tests ──

#[test]
fn test_affected_tasks_nothing_on_new_branch() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks { length items { name fullName reason { __typename } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["data"]["affectedTasks"]["length"], 0);
}

#[test]
fn test_affected_tasks_file_change() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    fs::write(tempdir.path().join("apps/my-app/new.js"), "foo").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks { items { name fullName package { name } reason { __typename } \
             } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();

    // my-app has build and maybefails scripts — both should be affected
    let my_app_tasks: Vec<&str> = items
        .iter()
        .filter(|i| i["package"]["name"] == "my-app")
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert!(
        my_app_tasks.contains(&"build"),
        "my-app#build should be affected: {items:?}"
    );
    assert!(
        my_app_tasks.contains(&"maybefails"),
        "my-app#maybefails should be affected: {items:?}"
    );

    // All my-app tasks should have TaskFileChanged reason
    for item in items.iter().filter(|i| i["package"]["name"] == "my-app") {
        assert_eq!(
            item["reason"]["__typename"], "TaskFileChanged",
            "expected TaskFileChanged for my-app task: {item:?}"
        );
    }
}

#[test]
fn test_affected_tasks_global_dep_change() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    // Change foo.txt which is a globalDependency
    fs::write(tempdir.path().join("foo.txt"), "changed").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks { length items { name package { name } reason { __typename } } \
             } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let length = json["data"]["affectedTasks"]["length"].as_i64().unwrap();
    // All tasks should be affected when a globalDependency changes
    assert!(
        length > 0,
        "all tasks should be affected when globalDependency changes"
    );

    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    // All should have GlobalDepsChanged reason
    for item in items {
        assert_eq!(
            item["reason"]["__typename"], "TaskGlobalDepsChanged",
            "expected TaskGlobalDepsChanged reason: {item:?}"
        );
    }
}

fn setup_affected_tasks_fixture_with_flags(dir: &std::path::Path, future_flags: serde_json::Value) {
    setup::setup_integration_test(dir, "affected_tasks_inputs", "npm@10.5.0", false).unwrap();
    if future_flags != serde_json::json!({}) {
        let turbo_json_path = dir.join("turbo.json");
        let mut turbo_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&turbo_json_path).unwrap()).unwrap();
        turbo_json["futureFlags"] = future_flags;
        fs::write(
            turbo_json_path,
            serde_json::to_string_pretty(&turbo_json).unwrap(),
        )
        .unwrap();
        git(dir, &["add", "turbo.json"]);
        git(dir, &["commit", "-m", "configure future flags", "--quiet"]);
    }
    git(dir, &["checkout", "-b", "my-branch"]);
}

fn setup_affected_tasks_fixture(dir: &std::path::Path) {
    setup_affected_tasks_fixture_with_flags(dir, serde_json::json!({}));
}

#[test]
fn test_affected_tasks_filter_by_task_name() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected_tasks_fixture(tempdir.path());

    // Change a source file — all tasks in lib-a should be affected
    fs::write(
        tempdir.path().join("packages/lib-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    // Without filter — should include build, test, and typecheck
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks { length items { name package { name } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let all_count = json["data"]["affectedTasks"]["length"].as_i64().unwrap();
    assert!(
        all_count >= 3,
        "should have at least build + test + typecheck for lib-a: got {all_count}"
    );

    // With filter — only test tasks
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks(tasks: [\"test\"]) { length items { name package { name } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    let task_ids: std::collections::HashSet<_> = items
        .iter()
        .map(|item| {
            format!(
                "{}#{}",
                item["package"]["name"].as_str().unwrap(),
                item["name"].as_str().unwrap()
            )
        })
        .collect();
    assert!(task_ids.contains("lib-a#test"));
    assert!(
        task_ids.contains("lib-a#build"),
        "task filter should retain execution dependencies: {items:?}"
    );
}

#[test]
fn test_affected_tasks_excludes_packages_without_script() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected_tasks_fixture(tempdir.path());

    // Change a file in lib-no-test (which has build + typecheck but NOT test)
    fs::write(
        tempdir.path().join("packages/lib-no-test/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    // affectedTasks(tasks: ["test"]) should NOT include lib-no-test
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks(tasks: [\"test\"]) { items { name package { name } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    for item in items {
        assert_ne!(
            item["package"]["name"], "lib-no-test",
            "lib-no-test has no test script and should not appear in affectedTasks(tasks: \
             [\"test\"])"
        );
    }

    // affectedTasks (no filter) should also not include phantom test task for
    // lib-no-test
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks { items { name package { name } } } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    let phantom_test = items
        .iter()
        .any(|item| item["package"]["name"] == "lib-no-test" && item["name"] == "test");
    assert!(
        !phantom_test,
        "lib-no-test#test should not appear — no test script in package.json"
    );

    // But lib-no-test's real tasks (build, typecheck) SHOULD still appear
    let has_build = items
        .iter()
        .any(|item| item["package"]["name"] == "lib-no-test" && item["name"] == "build");
    let has_typecheck = items
        .iter()
        .any(|item| item["package"]["name"] == "lib-no-test" && item["name"] == "typecheck");
    assert!(has_build, "lib-no-test#build should be affected");
    assert!(has_typecheck, "lib-no-test#typecheck should be affected");
}

fn affected_query_task_ids(dir: &Path, tasks: &[&str]) -> std::collections::HashSet<String> {
    let task_names = tasks
        .iter()
        .map(|task| format!("\"{task}\""))
        .collect::<Vec<_>>()
        .join(",");
    let query =
        format!("query {{ affectedTasks(tasks: [{task_names}]) {{ items {{ fullName }} }} }}");
    let output = run_turbo(dir, &["query", &query]);
    assert!(
        output.status.success(),
        "affected query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["data"]["affectedTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["fullName"].as_str().unwrap().to_string())
        .collect()
}

fn affected_run_task_ids(dir: &Path, tasks: &[&str]) -> std::collections::HashSet<String> {
    let mut args = vec!["run"];
    args.extend_from_slice(tasks);
    args.extend_from_slice(&["--affected", "--dry=json"]);
    let output = run_turbo(dir, &args);
    assert!(
        output.status.success(),
        "affected run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_affected_tasks_matches_run_for_virtual_task() {
    for future_flags in [
        serde_json::json!({}),
        serde_json::json!({ "affectedUsingTaskInputs": false }),
        serde_json::json!({ "affectedUsingTaskInputs": true }),
        serde_json::json!({ "filterUsingTasks": true }),
        serde_json::json!({ "strictTaskEntrypointSelection": true }),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        setup_affected_tasks_fixture_with_flags(tempdir.path(), future_flags.clone());

        fs::write(
            tempdir.path().join("packages/lib-a/index.ts"),
            "export const changed = true;",
        )
        .unwrap();

        let query_tasks = affected_query_task_ids(tempdir.path(), &["aggregate"]);
        let run_tasks = affected_run_task_ids(tempdir.path(), &["aggregate"]);
        assert_eq!(
            query_tasks, run_tasks,
            "affected query and run differ with {future_flags}"
        );
        assert!(query_tasks.contains("lib-a#aggregate"));
        assert!(query_tasks.contains("lib-a#build"));
    }
}

#[test]
fn test_affected_tasks_matches_run_with_command_overrides() {
    for command in [
        serde_json::json!(null),
        serde_json::json!(["echo", "aggregate"]),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        setup::setup_integration_test(tempdir.path(), "affected_tasks_inputs", "npm@10.5.0", false)
            .unwrap();

        let turbo_json_path = tempdir.path().join("turbo.json");
        let mut turbo_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&turbo_json_path).unwrap()).unwrap();
        turbo_json["futureFlags"] = serde_json::json!({
            "affectedUsingTaskInputs": true,
            "experimentalTaskCommand": true
        });
        turbo_json["tasks"]["lib-a#aggregate"] = serde_json::json!({
            "dependsOn": ["build"],
            "command": command
        });
        fs::write(
            &turbo_json_path,
            serde_json::to_string_pretty(&turbo_json).unwrap(),
        )
        .unwrap();
        git(tempdir.path(), &["add", "turbo.json"]);
        git(
            tempdir.path(),
            &["commit", "-m", "configure command override", "--quiet"],
        );
        git(tempdir.path(), &["checkout", "-b", "my-branch"]);

        fs::write(
            tempdir.path().join("packages/lib-a/index.ts"),
            "export const changed = true;",
        )
        .unwrap();

        let query_tasks = affected_query_task_ids(tempdir.path(), &["aggregate"]);
        let run_tasks = affected_run_task_ids(tempdir.path(), &["aggregate"]);
        assert_eq!(
            query_tasks, run_tasks,
            "affected query and run differ with command override {command}"
        );
    }
}

// ── turbo run --affected + affectedUsingTaskInputs future flag ──

const TURBO_JSON_WITH_TASK_INPUTS_FLAG: &str = r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "dependsOn": ["^build"],
      "outputs": []
    },
    "test": {
      "dependsOn": ["^build"],
      "inputs": ["$TURBO_DEFAULT$", "$TURBO_ROOT$/shared.txt", "!**/*.md"]
    },
    "typecheck": {
      "dependsOn": ["^build"],
      "inputs": ["$TURBO_DEFAULT$", "!**/*.md", "!**/*.test.ts"]
    }
  },
  "futureFlags": {
    "affectedUsingTaskInputs": true
  }
}
"#;

/// Sets up the `affected_tasks_inputs` fixture with the
/// `affectedUsingTaskInputs` future flag enabled.
fn setup_task_level_affected(dir: &Path) {
    setup::setup_integration_test(dir, "affected_tasks_inputs", "npm@10.5.0", false).unwrap();
    // Enable the future flag before branching so it's on main.
    fs::write(dir.join("turbo.json"), TURBO_JSON_WITH_TASK_INPUTS_FLAG).unwrap();
    fs::write(dir.join("shared.txt"), "original").unwrap();
    git(dir, &["add", "."]);
    git(
        dir,
        &["commit", "-m", "enable task-level affected", "--quiet"],
    );
    git(dir, &["checkout", "-b", "my-branch"]);
}

/// Returns `None` for a deferred task, whose hash a dry run cannot compute.
fn typecheck_hash(dir: &Path) -> Option<String> {
    let output = run_turbo(dir, &["run", "typecheck", "--filter=lib-a", "--dry=json"]);
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|task| task["taskId"] == "lib-a#typecheck")
        .expect("lib-a#typecheck")["hash"]
        .as_str()
        .map(str::to_string)
}

fn typecheck_affected(dir: &Path) -> (bool, bool) {
    let output = run_turbo(dir, &["run", "typecheck", "--affected", "--dry=json"]);
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let run = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .any(|task| task["taskId"] == "lib-a#typecheck");

    let output = run_turbo(dir, &["query", "affected", "--tasks", "typecheck"]);
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let query = json["data"]["affectedTasks"]["items"]
        .as_array()
        .expect("affected task items")
        .iter()
        .any(|task| task["fullName"] == "lib-a#typecheck");
    (run, query)
}

#[test]
fn test_task_level_affected_iff_task_hash_changes() {
    enum Inputs {
        Eager(&'static str),
        Jit(&'static str),
    }
    use Inputs::{Eager, Jit};

    let cases = [
        (Eager(r#"["src/**"]"#), "packages/lib-a/package.json", true),
        (
            Eager(r#"["src/**", "!package.json"]"#),
            "packages/lib-a/package.json",
            true,
        ),
        (Eager(r#"["src/**"]"#), "packages/lib-a/turbo.json", true),
        (Eager(r#"["src/**"]"#), "packages/lib-a/turbo.jsonc", true),
        (Eager(r#"["src"]"#), "packages/lib-a/src/index.ts", true),
        (
            Eager(r#"["src", "!src/gen"]"#),
            "packages/lib-a/src/gen/a.ts",
            false,
        ),
        (
            Eager(r#"["src", "!src/gen"]"#),
            "packages/lib-a/src/index.ts",
            true,
        ),
        (
            Eager(r#"["src/index.ts", "!src"]"#),
            "packages/lib-a/src/index.ts",
            true,
        ),
        (
            Eager(r#"["src/index.ts", "!src/**"]"#),
            "packages/lib-a/src/index.ts",
            true,
        ),
        (
            Jit(r#"[{"mode": "jit", "globs": ["src/**"]}]"#),
            "packages/lib-a/package.json",
            true,
        ),
        (Eager(r#"["src/**"]"#), "packages/lib-a/README.md", false),
        (
            Eager(r#"["$TURBO_DEFAULT$", "!package.json"]"#),
            "packages/lib-a/package.json",
            false,
        ),
    ];

    for (mode, changed_file, expected) in cases {
        let inputs = match mode {
            Eager(inputs) | Jit(inputs) => inputs,
        };
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup::setup_integration_test(dir, "affected_tasks_inputs", "npm@10.5.0", false).unwrap();
        fs::write(
            dir.join("turbo.json"),
            format!(
                r#"{{"futureFlags": {{"affectedUsingTaskInputs": true}},
                  "tasks": {{"typecheck": {{"inputs": {inputs}}}}}}}"#
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.join("packages/lib-a/src/gen")).unwrap();
        fs::write(dir.join("packages/lib-a/src/index.ts"), "export {};").unwrap();
        fs::write(dir.join("packages/lib-a/src/gen/a.ts"), "export {};").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "inputs", "--quiet"]);
        git(dir, &["checkout", "-b", "my-branch"]);

        let before = typecheck_hash(dir);
        let path = dir.join(changed_file);
        let mut contents = fs::read_to_string(&path).unwrap_or_default();
        if changed_file.ends_with("turbo.json") || changed_file.ends_with("turbo.jsonc") {
            contents = r#"{"extends": ["//"], "tasks": {}}"#.to_string();
        } else if changed_file.ends_with(".json") {
            let mut json: serde_json::Value =
                serde_json::from_str(&contents).unwrap_or_else(|_| serde_json::json!({}));
            json["description"] = serde_json::json!("changed");
            contents = json.to_string();
        } else {
            contents.push_str("\n// changed\n");
        }
        fs::write(&path, contents).unwrap();
        let after = typecheck_hash(dir);
        match mode {
            Eager(_) => assert_eq!(
                after.expect("eager hash after edit") != before.expect("eager hash before edit"),
                expected,
                "hash change for inputs {inputs} and {changed_file}"
            ),
            Jit(_) => {
                assert_eq!(before, None, "JIT hashes are deferred during dry runs");
                assert_eq!(after, None, "JIT hashes are deferred during dry runs");
            }
        }
        assert_eq!(
            typecheck_affected(dir),
            (expected, expected),
            "(run, query) affectedness for inputs {inputs} and {changed_file}"
        );
    }
}

#[test]
fn test_task_level_affected_tracked_outputs_match_hashes() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Committed,
        Untracked,
        RemovedFromIndex,
        Deleted,
    }
    use Change::*;

    for (file, change, inputs, expected) in [
        ("dist/LICENSE", Committed, r#"["src/**"]"#, true),
        ("dist/excluded.txt", Committed, r#"["src/**"]"#, false),
        ("dist/generated.txt", Untracked, r#"["src/**"]"#, false),
        ("src/index.ts", Committed, r#"["src/**"]"#, true),
        (
            "dist/excluded.txt",
            Committed,
            r#"["$TURBO_DEFAULT$"]"#,
            true,
        ),
        ("dist/LICENSE", Committed, r#"["src/**", "!dist/**"]"#, true),
        ("dist/LICENSE", RemovedFromIndex, r#"["src/**"]"#, true),
        ("dist/LICENSE", Deleted, r#"["src/**"]"#, true),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup::setup_integration_test(dir, "affected_tasks_inputs", "npm@10.5.0", false).unwrap();
        fs::write(
            dir.join("turbo.json"),
            format!(
                r#"{{"futureFlags": {{"affectedUsingTaskInputs": true}},
                  "tasks": {{"typecheck": {{"inputs": {inputs},
                  "outputs": ["dist/**", "!dist/excluded.txt"]}}}}}}"#
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.join("packages/lib-a/src")).unwrap();
        fs::create_dir_all(dir.join("packages/lib-a/dist")).unwrap();
        fs::write(dir.join("packages/lib-a/src/index.ts"), "original").unwrap();
        fs::write(dir.join("packages/lib-a/dist/LICENSE"), "original").unwrap();
        fs::write(dir.join("packages/lib-a/dist/excluded.txt"), "original").unwrap();
        git(dir, &["add", "."]);
        git(
            dir,
            &[
                "add",
                "-f",
                "packages/lib-a/dist/LICENSE",
                "packages/lib-a/dist/excluded.txt",
            ],
        );
        git(dir, &["commit", "-m", "tracked output inputs", "--quiet"]);
        git(dir, &["checkout", "-b", "my-branch"]);

        let before = typecheck_hash(dir).unwrap();
        let path = format!("packages/lib-a/{file}");
        match change {
            Deleted => fs::remove_file(dir.join(&path)).unwrap(),
            _ => fs::write(dir.join(&path), "changed").unwrap(),
        }
        match change {
            Committed | Deleted => git(dir, &["add", "-A", "--", &path]),
            RemovedFromIndex => git(dir, &["rm", "--cached", "--", &path]),
            Untracked => {}
        }
        if !matches!(change, Untracked) {
            git(dir, &["commit", "-m", "change selected file", "--quiet"]);
        }
        let after = typecheck_hash(dir).unwrap();
        assert_eq!(
            before != after,
            expected,
            "hash change for {file}, inputs={inputs}"
        );
        assert_eq!(
            typecheck_affected(dir),
            (expected, expected),
            "(run, query) affectedness for {file}, change={change:?}, inputs={inputs}"
        );
    }
}

#[test]
fn test_task_level_affected_root_package_json_without_lockfile() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup::setup_integration_test(dir, "affected_tasks_inputs", "npm@10.5.0", false).unwrap();
    fs::write(dir.join("turbo.json"), TURBO_JSON_WITH_TASK_INPUTS_FLAG).unwrap();
    // Without a lockfile, external resolution is unavailable and the global
    // hash falls back to the root manifest.
    fs::remove_file(dir.join("package-lock.json")).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "drop the lockfile", "--quiet"]);
    git(dir, &["checkout", "-b", "my-branch"]);

    let before = typecheck_hash(dir).expect("eager hash before edit");

    // A dependency only the root manifest names, with no lockfile to record it.
    let root_pkg = dir.join("package.json");
    let mut pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&root_pkg).unwrap()).unwrap();
    pkg["devDependencies"] = serde_json::json!({ "left-pad": "1.3.0" });
    fs::write(&root_pkg, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();

    let after = typecheck_hash(dir).expect("eager hash after edit");
    assert_ne!(
        before, after,
        "the root manifest is a global hash input without a lockfile"
    );
    assert_eq!(
        typecheck_affected(dir),
        (true, true),
        "(run, query) affectedness for a root manifest change without a lockfile"
    );
}

#[test]
fn test_task_level_affected_root_package_json_not_global() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    // root package.json is not in the global hash when a lockfile exists,
    // so changing it should not cause all tasks to be affected.
    let root_pkg = tempdir.path().join("package.json");
    let contents = fs::read_to_string(&root_pkg).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["description"] = serde_json::Value::String("changed".to_string());
    fs::write(&root_pkg, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "test",
            "typecheck",
            "--affected",
            "--dry=json",
        ],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("failed to parse dry run JSON: {e}\nstdout: {stdout}"));

    let tasks = json["tasks"].as_array().expect("tasks array");
    assert!(
        tasks.is_empty(),
        "root package.json change should not globally affect tasks: {tasks:?}"
    );
}

#[test]
fn test_task_level_affected_filter_limits_scheduled_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    // Both independent packages are affected, but only the filtered package
    // should remain an execution entrypoint.
    fs::write(
        tempdir.path().join("packages/lib-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();
    fs::write(
        tempdir.path().join("packages/lib-no-test/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--affected",
            "--filter=lib-no-test",
            "--dry=json",
        ],
    );
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let task_ids: Vec<_> = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("task ID"))
        .collect();
    assert_eq!(task_ids, ["lib-no-test#build"]);
}

#[test]
fn test_task_level_affected_filter_does_not_promote_execution_dependency() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    // app-a#build is affected and depends on lib-a#build. Filtering to lib-a
    // must not promote that unaffected execution dependency to an entrypoint.
    fs::write(
        tempdir.path().join("packages/app-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--affected", "--filter=lib-a", "--dry=json"],
    );
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packages"], serde_json::json!([]));
    assert_eq!(json["tasks"], serde_json::json!([]));
}

#[test]
fn test_task_level_affected_filter_retains_execution_dependencies() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    fs::write(
        tempdir.path().join("packages/app-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--affected", "--filter=app-a", "--dry=json"],
    );
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut task_ids: Vec<_> = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("task ID"))
        .collect();
    task_ids.sort_unstable();
    assert_eq!(task_ids, ["app-a#build", "lib-a#build"]);
}

#[test]
fn test_task_level_affected_filter_reports_task_input_package() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    // This root file is not a package-level change, but it is an explicit task
    // input for test. Task-level affectedness must drive both scheduling and
    // the reported package list.
    fs::write(tempdir.path().join("shared.txt"), "changed").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "test", "--affected", "--filter=lib-a", "--dry=json"],
    );
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packages"], serde_json::json!(["lib-a"]));
    let task_ids: Vec<_> = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("task ID"))
        .collect();
    assert_eq!(task_ids, ["lib-a#test"]);
}

#[test]
fn test_task_level_affected_respects_inferred_package_scope() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_task_level_affected(tempdir.path());

    fs::write(
        tempdir.path().join("packages/lib-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();
    fs::write(
        tempdir.path().join("packages/lib-no-test/index.ts"),
        "export const changed = true;",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--affected",
            "--pkg-inference-root=packages/lib-no-test",
            "--dry=json",
        ],
    );
    assert!(
        output.status.success(),
        "turbo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packages"], serde_json::json!(["lib-no-test"]));
    let task_ids: Vec<_> = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("task ID"))
        .collect();
    assert_eq!(task_ids, ["lib-no-test#build"]);
}

#[test]
fn test_affected_tasks_matches_run_task_input_flag_behavior() {
    for (future_flags, expected_lib_tasks) in [
        (
            serde_json::json!({}),
            [
                "lib-a#aggregate",
                "lib-a#build",
                "lib-a#test",
                "lib-a#typecheck",
            ]
            .as_slice(),
        ),
        (
            serde_json::json!({ "affectedUsingTaskInputs": false }),
            [
                "lib-a#aggregate",
                "lib-a#build",
                "lib-a#test",
                "lib-a#typecheck",
            ]
            .as_slice(),
        ),
        (
            serde_json::json!({ "affectedUsingTaskInputs": true }),
            ["lib-a#aggregate", "lib-a#build"].as_slice(),
        ),
        (
            serde_json::json!({ "filterUsingTasks": true }),
            ["lib-a#aggregate", "lib-a#build"].as_slice(),
        ),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        setup_affected_tasks_fixture_with_flags(tempdir.path(), future_flags.clone());
        fs::write(tempdir.path().join("packages/lib-a/README.md"), "changed").unwrap();

        let tasks = ["aggregate", "build", "test", "typecheck"];
        let query_tasks = affected_query_task_ids(tempdir.path(), &tasks);
        let run_tasks = affected_run_task_ids(tempdir.path(), &tasks);
        assert_eq!(
            query_tasks, run_tasks,
            "affected query and run differ with {future_flags}"
        );
        for task in expected_lib_tasks {
            assert!(
                query_tasks.contains(*task),
                "missing {task} with {future_flags}"
            );
        }
    }
}

#[test]
fn test_root_package_json_change_does_not_globally_affect_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected_tasks_fixture(tempdir.path());

    // root package.json is not in the global hash (when a lockfile exists),
    // so changing it should not mark all tasks as affected.
    let root_pkg = tempdir.path().join("package.json");
    let contents = fs::read_to_string(&root_pkg).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["description"] = serde_json::Value::String("changed".to_string());
    fs::write(&root_pkg, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["query", "query { affectedTasks { length } }"],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let length = json["data"]["affectedTasks"]["length"].as_i64().unwrap();
    assert_eq!(
        length, 0,
        "root package.json change should not globally affect tasks"
    );
}

#[test]
fn test_affected_tasks_with_explicit_base() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected_tasks_fixture(tempdir.path());

    // Commit a change, then query with base=HEAD to see no tasks affected
    fs::write(
        tempdir.path().join("packages/lib-a/index.ts"),
        "export const changed = true;",
    )
    .unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "change lib-a", "--quiet"]);

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks(base: \"HEAD\") { length } }",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["data"]["affectedTasks"]["length"], 0,
        "base=HEAD with no uncommitted changes should show 0 affected tasks"
    );
}

#[test]
fn test_affected_with_nonexistent_task_errors() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["run", "foobarbaz", "--affected", "--log-order", "grouped"],
    );
    assert!(
        !output.status.success(),
        "expected failure for non-existent task with --affected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("affected_nonexistent_task", stderr.to_string());
    });
}

// Query construction and success exit-code behavior are tested in-process.
// Keep this binary smoke for the query-error exit code.

#[test]
fn test_query_affected_exit_code_error_returns_2() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    // An invalid --base ref should produce a query error, which exits 2
    // (distinct from exit 1 meaning "affected results found").
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "affected",
            "--base",
            "nonexistent-ref-00000",
            "--exit-code",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "--exit-code should exit 2 on query errors, not 1"
    );
}

#[test]
fn test_query_affected_error_response_matches_graphql_shape() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    for (args, field) in [
        (
            &["query", "affected", "--base", "nonexistent-ref-00000"][..],
            "affectedTasks",
        ),
        (
            &[
                "query",
                "affected",
                "--packages",
                "--base",
                "nonexistent-ref-00000",
                "--exit-code",
            ][..],
            "affectedPackages",
        ),
    ] {
        let output = run_turbo(tempdir.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(json["data"].is_null(), "{json}");
        let errors = json["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{json}");
        assert_eq!(errors[0]["path"], serde_json::json!([field]), "{json}");
        assert_eq!(
            errors[0]["locations"],
            serde_json::json!([{ "line": 1, "column": 3 }]),
            "{json}"
        );
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("Failed to calculate affected packages"),
            "{json}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(r#"{{ {field}(base: "nonexistent-ref-00000""#)),
            "{stderr}"
        );
    }
}

#[test]
fn test_affected_with_filter_ls() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_affected(tempdir.path());

    // Change util → affected = {util, my-app}
    fs::write(tempdir.path().join("packages/util/new.js"), "hello").unwrap();

    // turbo ls --affected --filter=my-app should list only my-app
    let output = run_turbo(tempdir.path(), &["ls", "--affected", "--filter=my-app"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 package"), "expected 1 package: {stdout}");
    assert!(
        stdout.contains("my-app"),
        "my-app should be listed: {stdout}"
    );
}

// ── task-level affected detection scopes lockfile changes ──

const LOCKFILE_SCOPING_TASKS: [&str; 2] = ["build", "lint"];

/// pnpm lockfile-aware fixture where `b`'s `function-bind` resolution can be
/// bumped (`pnpm-lock.patch`) independently of the root's `turbo` resolution
/// (`turbo-bump.patch`). `a#build` depends on `b#build`, so it is a task-level
/// dependent of `b`, while `a#lint` is unrelated to `b`.
fn setup_lockfile_scoping(dir: &Path, future_flag: &str) {
    crate::common::setup_lockfile_test(dir, "pnpm");
    fs::write(
        dir.join("turbo.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "futureFlags": { future_flag: true },
            "tasks": {
                "build": { "outputs": [], "inputs": ["package.json"] },
                "lint": { "inputs": ["package.json"] },
                "a#build": {
                    "dependsOn": ["b#build"],
                    "outputs": [],
                    "inputs": ["package.json"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    for package in ["a", "b"] {
        let path = dir.join("apps").join(package).join("package.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        manifest["scripts"]["lint"] = serde_json::Value::from("echo linting");
        fs::write(&path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    }
    commit_all(dir, "configure task-level affected detection");
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(
        dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
            "--quiet",
        ],
    );
}

fn task_ids_from_dry_run(output: &std::process::Output) -> std::collections::BTreeSet<String> {
    assert!(
        output.status.success(),
        "dry run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect()
}

/// Tasks `turbo query affectedTasks` reports for the last commit.
fn task_ids_from_affected_tasks_query(dir: &Path) -> std::collections::BTreeSet<String> {
    let tasks = LOCKFILE_SCOPING_TASKS
        .iter()
        .map(|task| format!("\"{task}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        r#"query {{ affectedTasks(base: "HEAD~1", head: "HEAD", tasks: [{tasks}]) {{ items {{ fullName }} }} }}"#
    );
    let output = run_turbo(dir, &["query", &query]);
    assert!(
        output.status.success(),
        "query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["data"]["affectedTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["fullName"].as_str().unwrap().to_string())
        .collect()
}

/// Tasks selected for the last commit by `run --affected`, by
/// `turbo query affectedTasks`, and, with `filterUsingTasks`, by an explicit
/// `--filter=[HEAD~1]` git range.
fn lockfile_scoping_selections(
    dir: &Path,
    future_flag: &str,
) -> Vec<(&'static str, std::collections::BTreeSet<String>)> {
    let mut affected_args = vec!["run"];
    affected_args.extend(LOCKFILE_SCOPING_TASKS);
    affected_args.extend(["--affected", "--dry=json"]);
    let mut selections = vec![
        (
            "--affected",
            task_ids_from_dry_run(&run_turbo_with_env(
                dir,
                &affected_args,
                &[("TURBO_SCM_BASE", "HEAD~1"), ("TURBO_SCM_HEAD", "HEAD")],
            )),
        ),
        ("affectedTasks", task_ids_from_affected_tasks_query(dir)),
    ];
    if future_flag == "filterUsingTasks" {
        let mut filter_args = vec!["run"];
        filter_args.extend(LOCKFILE_SCOPING_TASKS);
        filter_args.extend(["--filter=[HEAD~1]", "--dry=json"]);
        selections.push((
            "--filter=[HEAD~1]",
            task_ids_from_dry_run(&run_turbo(dir, &filter_args)),
        ));
    }
    selections
}

#[test]
fn test_task_level_affected_scopes_lockfile_change_to_resolved_packages() {
    for future_flag in ["affectedUsingTaskInputs", "filterUsingTasks"] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_lockfile_scoping(dir, future_flag);

        // Only `b`'s function-bind resolution changes.
        crate::common::apply_lockfile_patch(dir, "pnpm-lock.yaml", "pnpm-lock.patch");
        commit_all(dir, "bump b's function-bind");

        for (selector, tasks) in lockfile_scoping_selections(dir, future_flag) {
            // `--affected` and `affectedTasks` add dependents of affected
            // tasks; a bare git-range filter selects only the directly
            // affected tasks.
            let expected: &[&str] = match selector {
                "--affected" | "affectedTasks" => &["a#build", "b#build", "b#lint"],
                _ => &["b#build", "b#lint"],
            };
            let expected: std::collections::BTreeSet<String> =
                expected.iter().copied().map(String::from).collect();
            assert_eq!(
                tasks, expected,
                "{future_flag} {selector}: a lockfile change resolved to `b` should select only \
                 `b`'s tasks (and their dependents for --affected and affectedTasks)"
            );
        }
    }
}

#[test]
fn test_task_level_affected_root_lockfile_change_selects_all_tasks() {
    for future_flag in ["affectedUsingTaskInputs", "filterUsingTasks"] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_lockfile_scoping(dir, future_flag);

        // The root's `turbo` resolution changes, which invalidates every
        // package.
        crate::common::apply_lockfile_patch(dir, "pnpm-lock.yaml", "turbo-bump.patch");
        commit_all(dir, "bump root turbo");

        let expected: std::collections::BTreeSet<String> =
            ["a#build", "a#lint", "b#build", "b#lint"]
                .map(String::from)
                .into();
        for (selector, tasks) in lockfile_scoping_selections(dir, future_flag) {
            assert_eq!(
                tasks, expected,
                "{future_flag} {selector}: a root dependency lockfile change should select every \
                 task"
            );
        }
    }
}

#[test]
fn test_task_level_affected_reads_lockfile_at_merge_base_of_diverged_base() {
    for future_flag in ["affectedUsingTaskInputs", "filterUsingTasks"] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_lockfile_scoping(dir, future_flag);
        git(dir, &["branch", "-M", "main"]);

        // The feature branch bumps `b`'s function-bind resolution...
        git(dir, &["checkout", "-b", "feature", "--quiet"]);
        crate::common::apply_lockfile_patch(dir, "pnpm-lock.yaml", "pnpm-lock.patch");
        commit_all(dir, "bump b's function-bind on feature");

        // ...and the base branch later lands the same bump independently, so
        // its tip lockfile equals the feature lockfile while the merge base
        // still has the old resolution.
        git(dir, &["checkout", "main", "--quiet"]);
        crate::common::apply_lockfile_patch(dir, "pnpm-lock.yaml", "pnpm-lock.patch");
        commit_all(dir, "bump b's function-bind on main");
        git(dir, &["checkout", "feature", "--quiet"]);

        let mut args = vec!["run"];
        args.extend(LOCKFILE_SCOPING_TASKS);
        args.extend(["--affected", "--dry=json"]);
        let tasks = task_ids_from_dry_run(&run_turbo_with_env(
            dir,
            &args,
            &[("TURBO_SCM_BASE", "main")],
        ));
        let expected: std::collections::BTreeSet<String> =
            ["a#build", "b#build", "b#lint"].map(String::from).into();
        assert_eq!(
            tasks, expected,
            "{future_flag} --affected: the lockfile must be compared at the merge base the \
             changed files were diffed against, not at the base branch tip"
        );

        if future_flag == "filterUsingTasks" {
            let mut args = vec!["run"];
            args.extend(LOCKFILE_SCOPING_TASKS);
            args.extend(["--filter=[main...HEAD]", "--dry=json"]);
            let tasks = task_ids_from_dry_run(&run_turbo(dir, &args));
            let expected: std::collections::BTreeSet<String> =
                ["b#build", "b#lint"].map(String::from).into();
            assert_eq!(
                tasks, expected,
                "{future_flag} --filter=[main...HEAD]: the lockfile must be compared at the merge \
                 base"
            );
        }
    }
}
