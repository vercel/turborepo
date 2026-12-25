//! turbo's native packages (`sources::native`): the tasks turbo derives for
//! Cargo crates and the test tasks of uv projects, with their `turbo.json`
//! definitions.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::fsx;
use turborepo_trace_tasks::{
    Options, TaskSet, discover,
    sources::Workspace,
    spec::{TaskId, TaskRef, TestRun},
};

/// A new repository below the temporary directory, resolved (macOS links it).
fn repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "trace-native-{name}-{}-{nanos}",
        std::process::id()
    ));
    // A directory of the test's own: never one that is already there.
    std::fs::create_dir(&dir).unwrap();
    for (rel, text) in files {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    dir.canonicalize().unwrap()
}

fn tasks(root: &Path, rels: &[&str]) -> TaskSet {
    let mut ws = Workspace::from_roots(root, rels);
    ws.model = turborepo_trace_testkit::repo_model(root);
    discover(&ws, &Options::default())
}

fn names(set: &TaskSet, rel: &str) -> Vec<String> {
    let mut v: Vec<String> = set
        .tasks
        .iter()
        .filter(|t| matches!(&t.id, TaskId::Script { package, .. } if package == rel))
        .map(|t| t.name.clone())
        .collect();
    v.sort();
    v
}

fn get<'a>(set: &'a TaskSet, rel: &str, name: &str) -> &'a turborepo_trace_tasks::Task {
    set.get(&TaskId::script(rel, name))
        .unwrap_or_else(|| panic!("no task {rel}#{name}"))
}

const CARGO_TURBO: &str = r#"{
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {
    "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] },
    "app#build": { "dependsOn": ["^build"], "outputs": ["dist/**", "out/**"] },
    "test": {}
  }
}"#;

fn cargo_files(turbo: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("turbo.json", turbo),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.metadata]\nname = \"acme\"\n",
        ),
        (
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib-a = { path = \
             \"../lib-a\" }\n",
        ),
        ("crates/app/src/main.rs", "fn main() {}\n"),
        (
            "crates/lib-a/Cargo.toml",
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\n",
        ),
        ("crates/lib-a/src/lib.rs", "pub fn f() {}\n"),
    ]
}

#[test]
fn nested_cargo_builds_only_watch_their_own_workspace() {
    let mut files = cargo_files(CARGO_TURBO);
    files.extend([
        ("fixtures/Cargo.toml", "[workspace]\nmembers = ['inner']\n"),
        (
            "fixtures/inner/Cargo.toml",
            "# [workspace]\n[package]\nname = 'inner'\nversion = '0.1.0'\n",
        ),
        ("fixtures/inner/src/lib.rs", ""),
    ]);
    let root = repo("nested-cargo", &files);
    let set = tasks(&root, &[".", "crates/app", "fixtures/inner"]);
    for (package, workspace) in [("fixtures/inner", "fixtures"), ("crates/app", "")] {
        let build = get(&set, package, "build");
        let sources: Vec<_> = build
            .spec
            .memberships
            .iter()
            .filter(|m| m.pattern == "**/*.rs")
            .map(|m| &m.dir)
            .collect();
        assert_eq!(sources, [&root.join(workspace)]);
    }
}

#[test]
fn nested_cargo_tools_inherit_configs_above_the_workspace() {
    let mut files = cargo_files(CARGO_TURBO);
    files.extend([
        ("rustfmt.toml", "max_width = 90\n"),
        (
            "fixtures/.clippy.toml",
            "too-many-arguments-threshold = 8\n",
        ),
        (
            "fixtures/nested/Cargo.toml",
            "[workspace]\nmembers = ['inner']\n",
        ),
        (
            "fixtures/nested/inner/Cargo.toml",
            "[package]\nname = 'inner'\nversion = '0.1.0'\n",
        ),
        ("fixtures/nested/inner/src/lib.rs", ""),
    ]);
    let root = repo("nested-config", &files);
    let package = "fixtures/nested/inner";
    let set = tasks(&root, &[".", package]);
    for (task, config) in [
        ("format", "rustfmt.toml"),
        ("lint", "fixtures/.clippy.toml"),
    ] {
        let inputs = &get(&set, package, task).spec.inputs;
        assert!(inputs.contains(&root.join(config)), "{task}: {inputs:?}");
    }
}

#[test]
fn cargo_task_discovery_respects_the_hosts_resolved_members() {
    let mut files = cargo_files(CARGO_TURBO);
    files.push((
        "crates/app/fixtures/Cargo.toml",
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    ));
    let root = repo("cargo-members", &files);
    let mut ws = Workspace::from_roots(
        &root,
        [".", "crates/app", "crates/lib-a", "crates/app/fixtures"],
    );
    ws.model = turborepo_trace_testkit::repo_model(&root);
    ws.cargo_members = Some(["crates/app".to_owned(), "crates/lib-a".to_owned()].into());
    let set = discover(&ws, &Options::default());
    assert!(names(&set, "crates/app/fixtures").is_empty());
    assert_eq!(
        get(&set, "crates/app", "build").lines,
        ["cargo build --package=app --locked"]
    );
    assert_eq!(
        get(&set, "crates/lib-a", "test").lines,
        ["cargo test --package=lib-a --locked"]
    );
}

#[test]
fn crates_have_the_tasks_turbo_derives() {
    let root = repo("cargo", &cargo_files(CARGO_TURBO));
    let set = tasks(&root, &[".", "crates/app", "crates/lib-a"]);
    assert_eq!(
        names(&set, "crates/app"),
        ["build", "check", "dev", "format", "lint", "run", "test"]
    );
    // A library has no binary to run.
    assert_eq!(
        names(&set, "crates/lib-a"),
        ["build", "check", "format", "lint", "test"]
    );
    let build = get(&set, "crates/app", "build");
    assert_eq!(build.lines, ["cargo build --package=app --locked"]);
    // `turbo.json`: the generic definition and the crate's own (`app#build`), and
    // what the command writes.
    assert!(
        build
            .spec
            .task_deps
            .iter()
            .any(|d| matches!(&d.target, TaskRef::Upstream { name } if name == "build")),
        "{:?}",
        build.spec.task_deps
    );
    let outputs: Vec<&Path> = build
        .spec
        .outputs
        .iter()
        .map(|o| o.path.as_path())
        .collect();
    for o in [
        root.join("crates/app/dist"),
        root.join("crates/app/out"),
        root.join("target"),
    ] {
        assert!(outputs.contains(&o.as_path()), "{o:?} not in {outputs:?}");
    }
    // The test task starts the crate's tests.
    let test = get(&set, "crates/lib-a", "test");
    assert_eq!(test.lines, ["cargo test --package=lib-a --locked"]);
    // The crate's tests, not the workspace's.
    assert!(
        test.spec.runs.iter().any(|r| matches!(
            r,
            TestRun::Tests { framework, dir } if framework == "cargo-test" && *dir == root.join("crates/lib-a")
        )),
        "{:?}",
        test.spec.runs
    );
}

/// A `[package]` in the root manifest is a package like any other: turbo
/// names it by its crate, and `<crate>#<task>` in `turbo.json` is its
/// definition.
#[test]
fn a_crate_at_the_repository_root_has_its_own_definitions() {
    let root = repo(
        "cargo-root",
        &[
            (
                "turbo.json",
                r#"{
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {
    "build": { "outputs": ["dist/**"] },
    "tool#build": { "outputs": ["out/**"] },
    "lib-a#build": { "outputs": ["gen/**"] }
  }
}"#,
            ),
            (
                "Cargo.toml",
                "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n\n[workspace]\nmembers = \
                 [\"crates/*\"]\n",
            ),
            ("src/main.rs", "fn main() {}\n"),
            (
                "crates/lib-a/Cargo.toml",
                "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\n",
            ),
            ("crates/lib-a/src/lib.rs", "pub fn f() {}\n"),
        ],
    );
    let set = tasks(&root, &[".", "crates/lib-a"]);
    let build = get(&set, ".", "build");
    assert_eq!(build.lines, ["cargo build --package=tool --locked"]);
    let outputs: Vec<&Path> = build
        .spec
        .outputs
        .iter()
        .map(|o| o.path.as_path())
        .collect();
    assert!(outputs.contains(&root.join("out").as_path()), "{outputs:?}");
    // Another crate's definition is not the root crate's.
    assert!(
        !outputs.contains(&root.join("gen").as_path()),
        "{outputs:?}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn crates_have_no_tasks_without_the_future_flag() {
    let root = repo(
        "cargo-off",
        &cargo_files(r#"{ "tasks": { "build": { "outputs": ["dist/**"] } } }"#),
    );
    let set = tasks(&root, &[".", "crates/app", "crates/lib-a"]);
    assert!(names(&set, "crates/app").is_empty());
    assert!(names(&set, "crates/lib-a").is_empty());
}

#[test]
fn uv_projects_that_declare_pytest_have_a_test_task() {
    let root = repo(
        "uv",
        &[
            (
                "turbo.json",
                r#"{ "futureFlags": { "experimentalPythonWorkspaces": true }, "tasks": { "test": {} } }"#,
            ),
            (
                "pyproject.toml",
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n",
            ),
            (
                "packages/py-app/pyproject.toml",
                "[project]\nname = \"py-app\"\nversion = \"0.1.0\"\n\n[dependency-groups]\ndev = \
                 [\"pytest>=8\"]\n",
            ),
            (
                "packages/py-lib/pyproject.toml",
                "[project]\nname = \"py-lib\"\nversion = \"0.1.0\"\ndependencies = \
                 [\"requests\"]\n",
            ),
        ],
    );
    let set = tasks(&root, &[".", "packages/py-app", "packages/py-lib"]);
    assert_eq!(names(&set, "packages/py-app"), ["test"]);
    assert!(names(&set, "packages/py-lib").is_empty());
    // The root declares no pytest: the workspace has no test task.
    assert!(names(&set, ".").is_empty());
    let test = get(&set, "packages/py-app", "test");
    assert_eq!(
        test.lines,
        ["uv run --active --frozen --package py-app pytest packages/py-app"]
    );
    assert!(
        test.spec
            .runs
            .iter()
            .any(|r| matches!(r, TestRun::Tests { framework, .. } if framework == "pytest")),
        "{:?}",
        test.spec.runs
    );
}

/// turbo derives no task from a dependency with an environment marker: a
/// project that names pytest only that way has no test task.
#[test]
fn a_uv_project_with_pytest_behind_a_marker_has_no_test_task() {
    let root = repo(
        "uv-marker",
        &[
            (
                "turbo.json",
                r#"{ "futureFlags": { "experimentalPythonWorkspaces": true }, "tasks": { "test": {} } }"#,
            ),
            (
                "pyproject.toml",
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n",
            ),
            (
                "packages/py-app/pyproject.toml",
                "[project]\nname = \"py-app\"\nversion = \"0.1.0\"\ndependencies = [\"pytest; \
                 python_version >= '3.12'\"]\n\n[dependency-groups]\ndev = [\"pytest>=8 ; \
                 sys_platform == 'linux'\"]\n",
            ),
        ],
    );
    let set = tasks(&root, &[".", "packages/py-app"]);
    assert!(names(&set, "packages/py-app").is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn go_modules_have_the_tasks_turbo_derives() {
    let root = repo(
        "go",
        &[
            (
                "turbo.json",
                r#"{ "futureFlags": { "experimentalGoWorkspaces": true }, "tasks": { "build": { "outputs": ["dist/**"] }, "api#build": { "dependsOn": ["^build"], "outputs": ["dist/**"] } } }"#,
            ),
            (
                "go.work",
                "go 1.22\n\nuse (\n\t./apps/api\n\t./packages/lib\n)\n",
            ),
            ("apps/api/go.mod", "module example.com/api\n\ngo 1.22\n"),
            (
                "apps/api/main.go",
                "// Command api.\npackage main\n\nfunc main() {}\n",
            ),
            ("apps/api/main_test.go", "package main\n"),
            ("apps/api/internal/x/x.go", "package x\n"),
            (
                "packages/lib/go.mod",
                "module example.com/lib/v2\n\ngo 1.22\n",
            ),
            ("packages/lib/lib.go", "package lib\n"),
            ("packages/lib/cmd/a/main.go", "package main\n"),
            ("packages/lib/cmd/b/main.go", "package main\n"),
            ("tools/other/go.mod", "module example.com/other\n"),
            ("tools/other/main.go", "package main\n"),
        ],
    );
    // A linked directory is no part of the module, as for `go build ./...`: its
    // main package does not count. (Through the cache of a graph build, which
    // lists a link to a directory as a directory.)
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("packages/lib/cmd"), root.join("apps/api/linked"))
        .unwrap();
    let set = fsx::with_fs(&fsx::cache(), || {
        tasks(&root, &[".", "apps/api", "packages/lib", "tools/other"])
    });
    assert_eq!(
        names(&set, "apps/api"),
        ["build", "dev", "format", "lint", "test"]
    );
    // Two main packages: nothing to run, and the build selects every package.
    assert_eq!(
        names(&set, "packages/lib"),
        ["build", "format", "lint", "test"]
    );
    assert_eq!(get(&set, "packages/lib", "build").lines, ["go build ./..."]);
    // Not used by the `go.work`.
    assert!(names(&set, "tools/other").is_empty());
    let build = get(&set, "apps/api", "build");
    assert_eq!(build.lines, ["go build ."]);
    let outputs: Vec<&Path> = build
        .spec
        .outputs
        .iter()
        .map(|o| o.path.as_path())
        .collect();
    for o in [root.join("apps/api/api"), root.join("apps/api/dist")] {
        assert!(outputs.contains(&o.as_path()), "{o:?} not in {outputs:?}");
    }
    // `api#build` (turbo's name of the module's package) applies.
    assert!(
        build
            .spec
            .task_deps
            .iter()
            .any(|d| matches!(&d.target, TaskRef::Upstream { name } if name == "build")),
        "{:?}",
        build.spec.task_deps
    );
    let test = get(&set, "apps/api", "test");
    assert!(
        test.spec.runs.iter().any(|r| matches!(
            r,
            TestRun::Tests { framework, .. } if framework == "gotest"
        )),
        "{:?}",
        test.spec.runs
    );
}
