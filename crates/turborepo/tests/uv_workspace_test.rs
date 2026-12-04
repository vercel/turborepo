//! End-to-end tests for experimental Python (uv) workspace support.
#![cfg_attr(
    test,
    allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stderr)
)]

mod common;

use std::{fs, path::Path};

use common::setup;

fn uv_available() -> bool {
    let available = which::which("uv").is_ok();
    if !available {
        eprintln!("skipping: uv is not on PATH");
    }
    available
}

fn setup_uv_monorepo(dir: &Path) {
    setup::setup_integration_test(dir, "uv_monorepo", "npm@10.5.0", false).unwrap();
}

fn setup_uv_pure_workspace(dir: &Path) {
    setup_uv_fixture(dir, "uv_pure_workspace");
    assert!(
        !dir.join("package.json").exists(),
        "the pure uv fixture must have no package.json"
    );
}

fn setup_uv_native_tools(dir: &Path) {
    setup_uv_fixture(dir, "uv_native_tools");
}

fn setup_uv_fixture(dir: &Path, fixture: &str) {
    setup::copy_fixture(fixture, dir).unwrap();
    setup::setup_git(dir).unwrap();
}

fn run_uv(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("uv")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to execute uv")
}

fn run_turbo(dir: &Path, args: &[&str]) -> std::process::Output {
    let config_dir = tempfile::tempdir().expect("failed to create config tempdir");
    let mut command = common::turbo_command(dir);
    command.env("TURBO_CONFIG_DIR_PATH", config_dir.path());
    command
        .args(args)
        .output()
        .expect("failed to execute turbo")
}

fn assert_command_success(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn dry_run_tasks(dir: &Path, args: &[&str]) -> serde_json::Value {
    let mut full_args = args.to_vec();
    full_args.push("--dry-run=json");
    let output = run_turbo(dir, &full_args);
    assert_command_success(&output, "dry-run");
    serde_json::from_slice(&output.stdout).expect("dry-run emits JSON")
}

fn task_ids(json: &serde_json::Value) -> Vec<String> {
    json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("taskId").to_string())
        .collect()
}

fn find_task<'a>(json: &'a serde_json::Value, task_id: &str) -> &'a serde_json::Value {
    json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|task| task["taskId"] == task_id)
        .unwrap_or_else(|| panic!("{task_id} in task graph"))
}

fn append_manifest(dir: &Path, relative: &str, contents: &str) {
    use std::io::Write;

    let path = dir.join(relative);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(contents.as_bytes()).unwrap();
}

fn uv_dependency_graph_fixture() -> Option<tempfile::TempDir> {
    if !uv_available() {
        return None;
    }
    let fixture = tempfile::tempdir().unwrap();
    setup_uv_fixture(fixture.path(), "uv_dependency_graph");
    // Exercise real uv metadata, not the manifest-only fallback. This fixture's
    // lockfile was generated with a Hatch hook for dynamic dependencies.
    let metadata = run_uv(
        fixture.path(),
        &["workspace", "metadata", "--frozen", "--offline"],
    );
    assert_command_success(&metadata, "resolved uv workspace metadata");
    Some(fixture)
}

fn assert_root_project_dependency_rejected(dir: &Path) {
    let output = run_turbo(dir, &["build", "--filter=child-plugin", "--dry-run=json"]);
    assert!(
        !output.status.success(),
        "unsupported root dependency must fail"
    );
    assert_ne!(output.status.code(), Some(101), "discovery must not panic");
    // Diagnostic wrapping can split a hyphenated directory name as well as
    // insert gutters between words.
    let diagnostic = common::combined_output(&output)
        .split_whitespace()
        .filter(|word| *word != "|")
        .collect::<Vec<_>>()
        .join(" ");
    let compact_path = diagnostic.replace(' ', "").replace('\\', "/");
    assert!(
        compact_path.contains("child-plugin/pyproject.toml"),
        "{diagnostic}"
    );
    for expected in [
        "core-lib",
        "Dependencies on the root project are not supported by Turborepo",
        "into a workspace member directory",
    ] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
}

#[test]
fn test_uv_resolved_root_project_dependency_is_rejected() {
    if !uv_available() {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    setup_uv_fixture(fixture.path(), "uv_root_dependency");
    assert_command_success(
        &run_uv(
            fixture.path(),
            &["workspace", "metadata", "--frozen", "--offline"],
        ),
        "uv accepts the root library and its Hatch-based plugin",
    );
    // The dependency exists only in resolved metadata. Falling back to the
    // manifest would silently discard it and make this command succeed.
    assert_root_project_dependency_rejected(fixture.path());
}

#[test]
fn test_uv_fallback_root_project_dependency_is_rejected() {
    for source in [
        "",
        "{ workspace = true }",
        "{ path = '../..', editable = true }",
        "[{ workspace = true, marker = \"sys_platform == 'linux'\" }, { index = 'pypi' }]",
    ] {
        let fixture = tempfile::tempdir().unwrap();
        setup_uv_fixture(fixture.path(), "uv_root_dependency");
        fs::write(fixture.path().join("uv.lock"), "invalid lockfile").unwrap();
        fs::write(
            fixture.path().join("packages/child-plugin/pyproject.toml"),
            format!(
                "[project]\nname = 'child-plugin'\nversion = '0.1.0'\ndependencies = \
                 ['core-lib']\n{}",
                if source.is_empty() {
                    String::new()
                } else {
                    format!("[tool.uv.sources]\ncore-lib = {source}\n")
                }
            ),
        )
        .unwrap();
        assert_root_project_dependency_rejected(fixture.path());
    }
}

#[test]
fn test_uv_fallback_allows_external_override_of_root_project_name() {
    for source in [
        "{ index = 'pypi' }",
        "{ git = 'https://example.com/core-lib.git' }",
    ] {
        let fixture = tempfile::tempdir().unwrap();
        setup_uv_fixture(fixture.path(), "uv_root_dependency");
        fs::write(fixture.path().join("uv.lock"), "invalid lockfile").unwrap();
        fs::write(
            fixture.path().join("packages/child-plugin/pyproject.toml"),
            format!(
                "[project]\nname = 'child-plugin'\nversion = '0.1.0'\ndependencies = \
                 ['core-lib']\n[tool.uv.sources]\ncore-lib = {source}\n"
            ),
        )
        .unwrap();
        let tasks = dry_run_tasks(fixture.path(), &["check", "--filter=child-plugin"]);
        assert_eq!(task_ids(&tasks), ["child-plugin#check"]);
    }
}

#[test]
fn test_uv_resolved_direct_dependencies() {
    let Some(fixture) = uv_dependency_graph_fixture() else {
        return;
    };
    let output = run_turbo(
        fixture.path(),
        &[
            "query",
            "{ packages { items { name directDependencies { items { name } } } } }",
        ],
    );
    assert_command_success(&output, "query resolved package graph");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("using conservative Python task hashing"),
        "graph tests require exact uv resolution: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = graph["data"]["packages"]["items"].as_array().unwrap();
    for (name, expected) in [
        ("extras-app", vec!["feature-lib", "py-lib"]),
        ("dynamic-app", vec!["feature-lib", "py-lib"]),
        ("py-lib", vec!["feature-lib", "leaf-lib"]),
        ("unrelated", vec![]),
    ] {
        let package = packages.iter().find(|p| p["name"] == name).unwrap();
        let mut dependencies = package["directDependencies"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|dependency| dependency["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        dependencies.sort();
        assert_eq!(
            dependencies, expected,
            "{name}: preserve resolved extras and dynamic edges without flattening transitive \
             packages"
        );
    }
}

#[test]
fn test_uv_resolved_dynamic_dependency_build_order() {
    let Some(fixture) = uv_dependency_graph_fixture() else {
        return;
    };
    let json = dry_run_tasks(fixture.path(), &["build", "--filter=dynamic-app"]);
    assert_eq!(
        task_ids(&json),
        [
            "dynamic-app#build",
            "feature-lib#build",
            "leaf-lib#build",
            "py-lib#build"
        ],
        "^build must include dependencies resolved by the Hatch metadata hook"
    );
    assert_eq!(
        find_task(&json, "dynamic-app#build")["dependencies"],
        serde_json::json!(["feature-lib#build", "py-lib#build"])
    );
    assert_eq!(
        find_task(&json, "py-lib#build")["dependencies"],
        serde_json::json!(["feature-lib#build", "leaf-lib#build"])
    );
}

#[test]
fn test_uv_resolved_dynamic_dependency_affectedness() {
    let Some(fixture) = uv_dependency_graph_fixture() else {
        return;
    };
    fs::write(
        fixture
            .path()
            .join("packages/leaf-lib/src/leaf_lib/__init__.py"),
        "VALUE = 'changed'\n",
    )
    .unwrap();
    let json = dry_run_tasks(fixture.path(), &["check", "--filter=...[HEAD]"]);
    let packages = json["packages"].as_array().unwrap();
    for name in ["dynamic-app", "extras-app", "py-lib", "leaf-lib"] {
        assert!(
            packages.contains(&serde_json::json!(name)),
            "a leaf source change must select its resolved dependent {name}: {packages:?}"
        );
    }
    for name in ["feature-lib", "unrelated"] {
        assert!(
            !packages.contains(&serde_json::json!(name)),
            "a leaf source change must not select {name}: {packages:?}"
        );
    }
}

#[test]
fn test_uv_resolved_dynamic_dependency_hashes() {
    let Some(fixture) = uv_dependency_graph_fixture() else {
        return;
    };
    // check has no dependsOn: package inputs must invalidate it even without
    // a task edge to a dependency's build.
    let args = [
        "check",
        "--filter=dynamic-app",
        "--filter=extras-app",
        "--filter=unrelated",
    ];
    let before = dry_run_tasks(fixture.path(), &args);
    fs::write(
        fixture
            .path()
            .join("packages/py-lib/src/py_lib/__init__.py"),
        "VALUE = 'changed'\n",
    )
    .unwrap();
    let after = dry_run_tasks(fixture.path(), &args);
    for task in ["dynamic-app#check", "extras-app#check"] {
        let before_hash = find_task(&before, task)["hash"].as_str().unwrap();
        let after_hash = find_task(&after, task)["hash"].as_str().unwrap();
        assert_ne!(
            before_hash, after_hash,
            "a resolved dependency's source change must invalidate {task}"
        );
    }
    assert_eq!(
        find_task(&before, "unrelated#check")["hash"]
            .as_str()
            .unwrap(),
        find_task(&after, "unrelated#check")["hash"]
            .as_str()
            .unwrap(),
        "unrelated tasks must keep their hashes"
    );
}

#[test]
fn test_uv_packages_in_task_graph() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_monorepo(tempdir.path());

    let json = dry_run_tasks(tempdir.path(), &["build"]);
    let ids = task_ids(&json);
    assert!(ids.contains(&"js-pkg#build".to_string()), "ids: {ids:?}");
    assert!(ids.contains(&"py-app#build".to_string()), "ids: {ids:?}");
    assert!(ids.contains(&"py-lib#build".to_string()), "ids: {ids:?}");

    let py_app = find_task(&json, "py-app#build");
    let dependencies: Vec<&str> = py_app["dependencies"]
        .as_array()
        .expect("dependencies array")
        .iter()
        .filter_map(|dependency| dependency.as_str())
        .collect();
    assert!(
        dependencies.contains(&"py-lib#build"),
        "py-app#build must depend on py-lib#build: {dependencies:?}"
    );
    assert_eq!(py_app["command"], "uv build --package=py-app");
}

#[test]
fn test_uv_quality_selection_wiring_smoke() {
    let pure = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(pure.path());
    assert_eq!(
        task_ids(&dry_run_tasks(pure.path(), &["format"])),
        ["acme#format"]
    );
    assert_eq!(
        task_ids(&dry_run_tasks(pure.path(), &["check"])),
        ["acme#check"]
    );

    let mixed = tempfile::tempdir().unwrap();
    setup_uv_native_tools(mixed.path());
    assert_eq!(
        task_ids(&dry_run_tasks(mixed.path(), &["format"])),
        ["py-app#format", "py-lib#format"]
    );
}

#[test]
fn test_uv_filter_by_package() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());

    let json = dry_run_tasks(tempdir.path(), &["build", "--filter=py-lib"]);
    assert_eq!(json["packages"], serde_json::json!(["py-lib"]));
    assert_eq!(task_ids(&json), vec!["py-lib#build".to_string()]);

    let json = dry_run_tasks(tempdir.path(), &["build", "--filter=py-app"]);
    assert_eq!(json["packages"], serde_json::json!(["py-app"]));
    // Package selection does not exclude the selected task's dependencies.
    assert_eq!(task_ids(&json), ["py-app#build", "py-lib#build"]);
    assert_eq!(
        find_task(&json, "py-app#build")["dependencies"],
        serde_json::json!(["py-lib#build"])
    );

    let json = dry_run_tasks(tempdir.path(), &["format", "--filter=py-app"]);
    assert_eq!(task_ids(&json), vec!["py-app#format".to_string()]);
    assert_eq!(
        find_task(&json, "py-app#format")["command"],
        "uv format -- packages/py-app"
    );

    let json = dry_run_tasks(tempdir.path(), &["check", "--filter=py-app"]);
    assert_eq!(task_ids(&json), vec!["py-app#check".to_string()]);
    assert_eq!(
        find_task(&json, "py-app#check")["command"],
        "uv check --frozen --package=py-app"
    );

    let json = dry_run_tasks(tempdir.path(), &["build"]);
    let ids = task_ids(&json);
    assert!(ids.contains(&"py-app#build".to_string()));
    assert!(ids.contains(&"py-lib#build".to_string()));
    assert!(
        !ids.contains(&"acme#build".to_string()),
        "the workspace aggregate does not build: {ids:?}"
    );
}

#[test]
fn test_uv_build_dependencies_and_hash_do_not_depend_on_entrypoint() {
    assert_uv_build_dependencies_and_hash_do_not_depend_on_entrypoint(false);
}

#[test]
fn test_uv_build_dependencies_and_hash_with_task_filtering() {
    assert_uv_build_dependencies_and_hash_do_not_depend_on_entrypoint(true);
}

fn assert_uv_build_dependencies_and_hash_do_not_depend_on_entrypoint(filter_using_tasks: bool) {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();
    setup_uv_pure_workspace(root);
    let config_path = root.join("turbo.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["futureFlags"]["filterUsingTasks"] = serde_json::json!(filter_using_tasks);
    config["tasks"]["check"]["dependsOn"] = serde_json::json!(["py-app#build"]);
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    // Reach the app build as a dependency rather than a requested entrypoint.
    let indirect = dry_run_tasks(root, &["run", "check"]);
    let indirect_app = find_task(&indirect, "py-app#build");
    let expected_dependencies = serde_json::json!(["py-lib#build"]);
    assert_eq!(indirect_app["dependencies"], expected_dependencies);
    let indirect_hash = indirect_app["hash"]
        .as_str()
        .expect("indirect py-app#build must have a computed hash");

    for args in [
        vec!["run", "build"],
        vec!["run", "build", "--only"],
        vec!["run", "build", "check"],
        vec!["run", "py-app#build"],
        vec!["run", "build", "--filter=py-app"],
    ] {
        let direct = dry_run_tasks(root, &args);
        let direct_app = find_task(&direct, "py-app#build");
        assert_eq!(
            direct_app["dependencies"], expected_dependencies,
            "build dependencies must not depend on entrypoint: {args:?}"
        );
        assert_eq!(
            direct_app["resolvedTaskDefinition"], indirect_app["resolvedTaskDefinition"],
            "build definition must not depend on entrypoint: {args:?}"
        );
        assert_eq!(
            direct_app["hash"].as_str(),
            Some(indirect_hash),
            "build hash must not depend on entrypoint: {args:?}"
        );
    }
}

#[test]
fn test_uv_root_native_tools_workspace_fanout_and_qualified_filter() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "pyproject.toml",
        r#"

[dependency-groups]
dev = ["Ruff", "black", "mypy", "ty", "pyright"]
"#,
    );
    let lock_before = fs::read(tempdir.path().join("uv.lock")).unwrap();

    let check = dry_run_tasks(tempdir.path(), &["check"]);
    let ids = task_ids(&check);
    for id in [
        "acme#check",
        "acme#check:mypy",
        "acme#check:ty",
        "acme#check:pyright",
    ] {
        assert!(ids.contains(&id.to_string()), "ids: {ids:?}");
    }
    let dependencies: Vec<&str> = find_task(&check, "acme#check")["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(
        dependencies,
        ["acme#check:mypy", "acme#check:pyright", "acme#check:ty"]
    );
    assert_eq!(
        find_task(&check, "acme#check:mypy")["command"],
        "uv run --active --frozen mypy packages/py-app packages/py-lib"
    );

    let format = dry_run_tasks(tempdir.path(), &["format"]);
    assert_eq!(task_ids(&format), vec!["acme#format".to_string()]);
    assert_eq!(
        find_task(&format, "acme#format")["command"],
        "uv run --active --frozen ruff format packages/py-app packages/py-lib"
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "format:ruff",
            "--filter=py-app",
            "--dry-run=json",
            "--",
            "--check",
        ],
    );
    assert_command_success(&output, "qualified formatter dry-run");
    let qualified: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(task_ids(&qualified), vec!["py-app#format:ruff".to_string()]);
    assert_eq!(
        find_task(&qualified, "py-app#format:ruff")["command"],
        "uv run --active --frozen ruff format packages/py-app"
    );

    let warning_output = run_turbo(tempdir.path(), &["format", "--dry-run=json"]);
    assert_command_success(&warning_output, "formatter warning dry-run");
    let stderr = String::from_utf8_lossy(&warning_output.stderr);
    assert_eq!(stderr.matches("declares multiple formatters").count(), 1);
    for expected in [
        "scope \"acme\"",
        "ruff, black",
        "selected ruff",
        "Ruff before Black",
        "format:ruff, format:black",
    ] {
        assert!(stderr.contains(expected), "missing {expected:?}: {stderr}");
    }
    assert_eq!(
        fs::read(tempdir.path().join("uv.lock")).unwrap(),
        lock_before
    );
}

#[test]
fn test_uv_compatible_member_tools_use_all_packages_entrypoint() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    for member in ["py-app", "py-lib"] {
        append_manifest(
            tempdir.path(),
            &format!("packages/{member}/pyproject.toml"),
            "\n[dependency-groups]\ndev = [\"ruff\"]\n",
        );
    }

    let lint = dry_run_tasks(tempdir.path(), &["lint"]);
    assert!(task_ids(&lint).contains(&"acme#lint".to_string()));
    assert_eq!(
        find_task(&lint, "acme#lint:ruff")["command"],
        "uv run --active --frozen --all-packages ruff check packages/py-app packages/py-lib"
    );

    let filtered = dry_run_tasks(tempdir.path(), &["lint:ruff", "--filter=py-app"]);
    assert_eq!(task_ids(&filtered), ["py-app#lint:ruff"]);
    assert_eq!(
        find_task(&filtered, "py-app#lint:ruff")["command"],
        "uv run --active --frozen --package py-app ruff check packages/py-app"
    );
}

#[test]
fn test_uv_quality_hash_projection_smoke() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_native_tools(tempdir.path());
    let source = tempdir
        .path()
        .join("packages/py-app/src/py_app/__init__.py");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, "VALUE = 1\n").unwrap();
    let hash = || {
        let json = dry_run_tasks(tempdir.path(), &["lint:ruff", "--filter=acme"]);
        find_task(&json, "acme#lint:ruff")["hash"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let baseline = hash();
    fs::write(&source, "VALUE = 2\n").unwrap();
    let changed = hash();
    assert_ne!(baseline, changed, "member source must affect quality hash");
    let cache = source
        .parent()
        .unwrap()
        .join(".ruff_cache/nested/cache-file");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(cache, "generated\n").unwrap();
    assert_eq!(changed, hash(), "nested Ruff cache must not affect hash");
}

#[test]
fn test_uv_root_and_member_pytest_cli_wiring_smoke() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "pyproject.toml",
        "\n[dependency-groups]\ndev = [\"pytest\"]\n",
    );
    append_manifest(
        tempdir.path(),
        "packages/py-app/pyproject.toml",
        "\n[dependency-groups]\ndev = [\"pytest\"]\n",
    );

    // The CLI still has to co-select declarations at their owning scopes;
    // the in-process query/summary contracts inject those task observations.
    let json = dry_run_tasks(tempdir.path(), &["test"]);
    assert_eq!(task_ids(&json), ["acme#test", "py-app#test"]);
    assert!(!task_ids(&json).contains(&"py-lib#test".to_string()));
}

#[test]
fn test_uv_member_pytest_tasks_run_per_declaring_package() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "packages/py-app/pyproject.toml",
        "\n[dependency-groups]\ndev = [\"pytest\"]\n",
    );
    append_manifest(
        tempdir.path(),
        "packages/py-lib/pyproject.toml",
        "\n[dependency-groups]\ntests = [\"pytest\"]\n\n[tool.uv]\ndefault-groups = []\n",
    );

    // Retain the alternate-group wiring through the assembled CLI. The
    // root/member command projections are covered by injected crate tests.
    let test = dry_run_tasks(tempdir.path(), &["test", "--filter=py-lib"]);
    assert_eq!(task_ids(&test), ["py-lib#test"]);
    assert_eq!(
        find_task(&test, "py-lib#test")["command"],
        "uv run --active --frozen --package py-lib --no-default-groups --group tests pytest \
         packages/py-lib"
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "test",
            "--filter=py-app",
            "--dry-run=json",
            "--",
            "-k",
            "smoke",
        ],
    );
    assert_command_success(&output, "member pytest pass-through dry-run");
    let filtered: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        find_task(&filtered, "py-app#test")["command"],
        "uv run --active --frozen --package py-app pytest packages/py-app"
    );
}

#[test]
fn test_uv_explicit_test_command_does_not_require_pytest_declaration() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "futureFlags": {
    "experimentalPythonWorkspaces": true,
    "experimentalTaskCommand": true
  },
  "tasks": {
    "test": {
      "command": { "python": ["echo", "configured-python-test"] }
    }
  }
}"#,
    )
    .unwrap();

    let test = dry_run_tasks(tempdir.path(), &["test", "--filter=py-app"]);
    assert_eq!(task_ids(&test), ["py-app#test"]);
    assert_eq!(
        find_task(&test, "py-app#test")["command"],
        "echo configured-python-test"
    );
}

#[test]
fn test_uv_multi_child_check_rejects_pass_through_args() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "pyproject.toml",
        "\n[dependency-groups]\ndev = [\"mypy\", \"ty\", \"pyright\"]\n",
    );

    let output = run_turbo(tempdir.path(), &["check", "--", "--strict"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("qualified dependency tasks"),
        "stderr: {stderr}"
    );
    for qualified in ["acme#check:mypy", "acme#check:ty", "acme#check:pyright"] {
        assert!(stderr.contains(qualified), "missing {qualified}: {stderr}");
    }
}

#[test]
fn test_uv_native_tools_are_visible_to_query_in_mixed_repo() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_monorepo(tempdir.path());
    append_manifest(
        tempdir.path(),
        "pyproject.toml",
        "\n[dependency-groups]\ndev = [\"ruff\", \"mypy\"]\n",
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { package(name: \"py-app\") { tasks { items { name } } } }",
        ],
    );
    assert_command_success(&output, "native task query");
    let query = String::from_utf8_lossy(&output.stdout);
    for task in ["lint", "lint:ruff", "format", "format:ruff", "check:mypy"] {
        assert!(
            query.contains(&format!("\"name\": \"{task}\"")),
            "query: {query}"
        );
    }
}

#[test]
fn test_uv_workspace_falls_back_with_unparsable_lockfile() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    let lockfile = tempdir.path().join("uv.lock");
    fs::write(&lockfile, "not valid lockfile TOML").unwrap();
    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=py-app", "--dry-run=json"],
    );
    assert!(output.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(combined.contains("using conservative Python task hashing"));
    let first: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let first_hash = first["tasks"][0]["hash"].as_str().unwrap().to_string();
    fs::write(&lockfile, "still invalid, but different").unwrap();
    let second = run_turbo(
        tempdir.path(),
        &["build", "--filter=py-app", "--dry-run=json"],
    );
    assert!(second.status.success());
    let second: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_ne!(first_hash, second["tasks"][0]["hash"].as_str().unwrap());
}

#[test]
fn test_uv_fallback_workspace_source_overrides_local_file_reference() {
    for source_at_root in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        setup_uv_pure_workspace(tempdir.path());
        fs::write(tempdir.path().join("uv.lock"), "not valid lockfile TOML").unwrap();
        let source = "\n[tool.uv.sources]\npy-lib = { workspace = true }\n";
        fs::write(
            tempdir.path().join("packages/py-app/pyproject.toml"),
            format!(
                "[project]\nname = \"py-app\"\nversion = \"0.1.0\"\nrequires-python = \
                 \">=3.9\"\ndependencies = [\"py-lib @ file:///nonexistent/vendor/py-lib\"]\n\n\
                 [build-system]\nrequires = [\"uv_build>=0.8,<2\"]\nbuild-backend = \
                 \"uv_build\"\n{}",
                if source_at_root { "" } else { source }
            ),
        )
        .unwrap();
        if source_at_root {
            append_manifest(tempdir.path(), "pyproject.toml", source);
        }

        let output = run_turbo(
            tempdir.path(),
            &["build", "--filter=py-app", "--dry-run=json"],
        );
        assert_command_success(&output, "fallback with a workspace source override");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("using conservative Python task hashing")
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            find_task(&json, "py-app#build")["dependencies"],
            serde_json::json!(["py-lib#build"])
        );
    }
}

/// When the manifest fallback rejects a local path source, the output must
/// still explain why turbo left exact discovery.
#[test]
fn test_uv_fallback_rejection_reports_why_it_fell_back() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    fs::write(tempdir.path().join("uv.lock"), "not valid lockfile TOML").unwrap();
    fs::write(
        tempdir.path().join("packages/py-app/pyproject.toml"),
        "[project]\nname = \"py-app\"\nversion = \"0.1.0\"\nrequires-python = \
         \">=3.9\"\ndependencies = [\"py-lib\", \"helper\"]\n\n[tool.uv.sources]\npy-lib = { \
         workspace = true }\nhelper = { path = \"../../vendor/helper\" }\n",
    )
    .unwrap();
    fs::create_dir_all(tempdir.path().join("vendor/helper")).unwrap();
    fs::write(
        tempdir.path().join("vendor/helper/pyproject.toml"),
        "[project]\nname = \"helper\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=py-app", "--dry-run=json"],
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{combined}");
    assert!(
        combined.contains("using conservative Python task hashing"),
        "{combined}"
    );
    // The diagnostic renderer wraps the error and prefixes continuation lines
    // with a gutter, so match its message independently of terminal width.
    let diagnostic = combined
        .lines()
        .map(|line| line.trim().trim_start_matches('|').trim())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        diagnostic.contains("only uv workspace members are supported"),
        "{combined}"
    );
}

#[test]
fn test_uv_lock_change_only_affects_dependency_closure() {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "packages/py-app/pyproject.toml",
        "\n[dependency-groups]\ndev = [\"ruff>=0.12.0,<=0.12.1\"]\n",
    );
    let lock = run_uv(
        tempdir.path(),
        &["lock", "--upgrade-package", "ruff==0.12.0"],
    );
    assert_command_success(&lock, "initial uv lock");
    let add = std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(tempdir.path())
        .output()
        .expect("git add runs");
    assert_command_success(&add, "git add");
    let commit = std::process::Command::new("git")
        .args(["commit", "-m", "add ruff"])
        .current_dir(tempdir.path())
        .output()
        .expect("git commit runs");
    assert_command_success(&commit, "git commit");

    let before = dry_run_tasks(tempdir.path(), &["run", "build", "--filter=py-app"]);

    // Keep the manifest unchanged so only lockfile analysis can select py-app.
    let lock = run_uv(
        tempdir.path(),
        &["lock", "--upgrade-package", "ruff==0.12.1"],
    );
    assert_command_success(&lock, "updated uv lock");
    let diff = std::process::Command::new("git")
        .args(["diff", "--name-only", "HEAD"])
        .current_dir(tempdir.path())
        .output()
        .expect("git diff runs");
    assert_command_success(&diff, "lockfile-only diff");
    assert_eq!(
        String::from_utf8(diff.stdout).unwrap().trim(),
        "uv.lock",
        "the dependency update must change only the lockfile"
    );

    let after = dry_run_tasks(
        tempdir.path(),
        &["run", "build", "--filter=[HEAD]", "--log-order", "grouped"],
    );
    // Lockfile changes can also select the repository root and the workspace
    // aggregate. Assert member affectedness separately from those root scopes.
    let packages = after["packages"]
        .as_array()
        .expect("selected packages array");
    assert!(
        packages.contains(&serde_json::json!("py-app")),
        "the member whose external dependency changed must be selected: {packages:?}"
    );
    assert!(
        !packages.contains(&serde_json::json!("py-lib")),
        "the unaffected library must not be selected: {packages:?}"
    );
    assert_eq!(task_ids(&after), ["py-app#build", "py-lib#build"]);
    assert_eq!(
        find_task(&after, "py-app#build")["dependencies"],
        serde_json::json!(["py-lib#build"]),
        "the unaffected library must remain as a task dependency"
    );
    for task_id in ["py-app#build", "py-lib#build"] {
        let before_hash = find_task(&before, task_id)["hash"]
            .as_str()
            .unwrap_or_else(|| panic!("{task_id} must have a computed baseline hash"));
        let after_hash = find_task(&after, task_id)["hash"]
            .as_str()
            .unwrap_or_else(|| panic!("{task_id} must have a computed updated hash"));
        if task_id == "py-app#build" {
            assert_ne!(
                before_hash, after_hash,
                "Ruff upgrade must invalidate {task_id}"
            );
        } else {
            assert_eq!(
                before_hash, after_hash,
                "Ruff upgrade must not invalidate {task_id}"
            );
        }
    }
}

#[test]
fn test_uv_build_caches_bundled_backend() {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());

    let config_dir = tempfile::tempdir().expect("failed to create config tempdir");
    let run = |args: &[&str]| {
        let mut command = common::turbo_command(tempdir.path());
        command
            .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
            .env("UV_NO_CONFIG", "1")
            .args(args)
            .output()
            .expect("failed to execute turbo")
    };
    let output = run(&["build", "--filter=py-app", "--dry-run=json"]);
    assert_command_success(&output, "build dry-run");
    let dry_run: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        find_task(&dry_run, "py-app#build")["resolvedTaskDefinition"]["cache"],
        true
    );

    let output = run(&["build", "--filter=py-app", "--log-order", "grouped"]);
    assert_command_success(&output, "first build");
    let wheel_exists = || {
        fs::read_dir(tempdir.path().join("dist"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".whl"))
            })
            .unwrap_or(false)
    };
    assert!(wheel_exists(), "uv build must produce a wheel in dist/");

    fs::remove_dir_all(tempdir.path().join("dist")).unwrap();
    let output = run(&["build", "--filter=py-app", "--log-order", "grouped"]);
    assert_command_success(&output, "cached build");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected build cache hit: {stdout}"
    );
    assert!(wheel_exists(), "cache hit must restore the wheel");
}

#[test]
fn test_uv_quality_tasks_are_cacheable_with_toolchain_identity() {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    append_manifest(
        tempdir.path(),
        "pyproject.toml",
        "\n[dependency-groups]\ndev = [\"ruff\"]\n",
    );
    let lock = std::process::Command::new("uv")
        .arg("lock")
        .current_dir(tempdir.path())
        .output()
        .expect("uv lock runs");
    assert_command_success(&lock, "uv lock");

    let config_dir = tempfile::tempdir().expect("failed to create config tempdir");
    let mut command = common::turbo_command(tempdir.path());
    let output = command
        .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env("UV_NO_CONFIG", "1")
        .args(["lint:ruff", "--filter=py-lib", "--dry-run=json"])
        .output()
        .expect("failed to execute turbo");
    assert_command_success(&output, "cacheable quality dry-run");
    let dry_run: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        find_task(&dry_run, "py-lib#lint:ruff")["resolvedTaskDefinition"]["cache"],
        true
    );
}

#[test]
fn test_uv_python_selector_is_projected_without_raw_value_hashing() {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());

    let python = std::process::Command::new("uv")
        .args(["python", "find", "--resolve-links", "--no-python-downloads"])
        .current_dir(tempdir.path())
        .output()
        .expect("uv python find runs");
    assert_command_success(&python, "uv python find");
    let python = String::from_utf8(python.stdout).unwrap();

    let dry_run = |home: &Path| {
        fs::create_dir_all(home).unwrap();
        let config_dir = tempfile::tempdir().expect("failed to create config tempdir");
        let output = common::turbo_command(tempdir.path())
            .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
            .env("UV_NO_CONFIG", "1")
            .env("UV_PYTHON", python.trim())
            .env("HOME", home)
            .env("APPDATA", home)
            .env("XDG_CONFIG_HOME", home)
            .args(["build", "--filter=py-app", "--dry-run=json"])
            .output()
            .expect("failed to execute turbo");
        assert_command_success(&output, "UV_PYTHON dry-run");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let first = dry_run(&tempdir.path().join("home-a"));
    let second = dry_run(&tempdir.path().join("home-b"));
    let task = find_task(&first, "py-app#build");
    assert_eq!(
        task["hash"],
        find_task(&second, "py-app#build")["hash"],
        "config roots must not fragment hashes when external config is disabled"
    );
    let definition = &task["resolvedTaskDefinition"];
    assert!(
        !definition["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "UV_PYTHON")
    );
    assert!(
        definition["passThroughEnv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "UV_PYTHON")
    );
}

#[test]
fn test_uv_virtual_environment_cannot_be_cached_as_output() {
    if !uv_available() {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "futureFlags": { "experimentalPythonWorkspaces": true },
  "tasks": { "build": { "outputs": ["$TURBO_ROOT$/.venv/**"] } }
}"#,
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=py-app", "--dry-run=json"],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot cache Python virtual environment")
            && stderr.contains(".venv")
            && stderr.contains("dist/**"),
        "expected actionable virtual environment output error: {stderr}"
    );
}

#[test]
fn test_uv_prune() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_pure_workspace(tempdir.path());
    // Root tool configuration is hashed into task inputs, so pruned tasks need it.
    for (name, contents) in [
        ("conftest.py", "import pytest\n"),
        ("ruff.toml", "line-length = 100\n"),
        ("pytest.ini", "[pytest]\n"),
        // Packaging configuration for a root project whose sources aren't kept.
        ("setup.cfg", "[options]\npackage_dir = =src\n"),
    ] {
        fs::write(tempdir.path().join(name), contents).unwrap();
    }

    let output = common::run_turbo_with_env(
        tempdir.path(),
        &["prune", "py-app"],
        &[("UV_NO_CONFIG", "1")],
    );
    assert_command_success(&output, "turbo prune");
    let out = tempdir.path().join("out");

    assert!(out.join("packages/py-app/pyproject.toml").exists());
    assert!(out.join("packages/py-lib/pyproject.toml").exists());
    for name in ["conftest.py", "ruff.toml", "pytest.ini"] {
        assert!(out.join(name).exists(), "{name} must be carried into out/");
    }
    assert!(
        !out.join("setup.cfg").exists(),
        "setup.cfg can configure an unpruned root package and must stay behind"
    );

    let lock = fs::read_to_string(out.join("uv.lock")).unwrap();
    assert!(lock.contains("name = \"py-app\""));
    assert!(lock.contains("name = \"py-lib\""));

    let manifest = fs::read_to_string(out.join("pyproject.toml")).unwrap();
    assert!(
        manifest.contains("packages/py-app") && manifest.contains("packages/py-lib"),
        "workspace members must be rewritten to the kept set: {manifest}"
    );
    assert!(manifest.contains(r#"name = "acme""#));

    if uv_available() {
        let check = std::process::Command::new("uv")
            .args(["lock", "--check"])
            .env("UV_NO_CONFIG", "1")
            .current_dir(&out)
            .output()
            .expect("uv runs");
        assert!(
            check.status.success(),
            "pruned workspace must pass `uv lock --check`\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
fn test_uv_prune_mixed_repo() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_uv_monorepo(tempdir.path());

    let output = common::run_turbo_with_env(
        tempdir.path(),
        &["prune", "py-lib"],
        &[("UV_NO_CONFIG", "1")],
    );
    assert_command_success(&output, "turbo prune");
    let out = tempdir.path().join("out");

    assert!(out.join("python/py-lib/pyproject.toml").exists());
    assert!(!out.join("python/py-app").exists());
    let lock = fs::read_to_string(out.join("uv.lock")).unwrap();
    assert!(lock.contains("name = \"py-lib\""));
    assert!(!lock.contains("name = \"py-app\""));
    let manifest = fs::read_to_string(out.join("pyproject.toml")).unwrap();
    assert!(manifest.contains("python/py-lib"));
    assert!(!manifest.contains("python/py-app"));
    assert!(out.join("package.json").exists());
}
