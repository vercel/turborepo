#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_methods)]

use std::{collections::BTreeSet, fs, path::Path};

use crate::common::setup;

#[cfg(unix)]
const SPY_LOG_ENV: &str = "TOOLCHAIN_SCOPE_SPY_LOG";

fn write_file(dir: &Path, relative: &str, contents: &str) {
    let path = dir.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, contents).unwrap();
}

fn write_js_sources(dir: &Path) {
    write_file(
        dir,
        "packages/js-lib/package.json",
        r#"{
  "name": "js-lib",
  "version": "0.0.0",
  "private": true,
  "scripts": {
    "build": "node -e \"require('fs').mkdirSync('dist',{recursive:true})\"",
    "js-only": "node -e \"process.stdout.write('js-only')\""
  }
}
"#,
    );
    write_file(
        dir,
        "packages/js-app/package.json",
        r#"{
  "name": "js-app",
  "version": "0.0.0",
  "private": true,
  "dependencies": {
    "js-lib": "0.0.0"
  },
  "scripts": {
    "build": "node -e \"require('fs').mkdirSync('dist',{recursive:true})\"",
    "js-only": "node -e \"process.stdout.write('js-only')\""
  }
}
"#,
    );
}

fn write_rust_sources(dir: &Path) {
    write_file(
        dir,
        "Cargo.toml",
        r#"[workspace]
members = ["crates/*"]
resolver = "2"

[workspace.metadata]
name = "toolchain-scope-rust"
"#,
    );
    write_file(
        dir,
        "Cargo.lock",
        r#"version = 4

[[package]]
name = "rust-app"
version = "0.1.0"
dependencies = [
 "rust-lib",
]

[[package]]
name = "rust-lib"
version = "0.1.0"
"#,
    );
    write_file(
        dir,
        "crates/rust-app/Cargo.toml",
        r#"[package]
name = "rust-app"
version = "0.1.0"
edition = "2021"

[dependencies]
rust-lib = { path = "../rust-lib" }
"#,
    );
    write_file(
        dir,
        "crates/rust-app/src/main.rs",
        "fn main() {\n    let _ = rust_lib::value();\n}\n",
    );
    write_file(
        dir,
        "crates/rust-lib/Cargo.toml",
        r#"[package]
name = "rust-lib"
version = "0.1.0"
edition = "2021"
"#,
    );
    write_file(
        dir,
        "crates/rust-lib/src/lib.rs",
        "pub fn value() -> u32 {\n    1\n}\n",
    );
}

#[cfg(unix)]
fn write_go_sources(dir: &Path) {
    write_file(
        dir,
        "go.work",
        "go 1.22\n\nuse (\n\t./apps/go-api\n\t./packages/go-lib\n)\n",
    );
    write_file(
        dir,
        "apps/go-api/go.mod",
        r#"module example.com/api

go 1.22

require example.com/lib v0.0.0

replace example.com/lib => ../../packages/go-lib
"#,
    );
    write_file(
        dir,
        "apps/go-api/main.go",
        "package main\n\nimport \"example.com/lib\"\n\nfunc main() {\n\t_ = lib.Value()\n}\n",
    );
    write_file(
        dir,
        "packages/go-lib/go.mod",
        "module example.com/lib\n\ngo 1.22\n",
    );
    write_file(
        dir,
        "packages/go-lib/lib.go",
        "package lib\n\nfunc Value() int {\n\treturn 1\n}\n",
    );
}

#[cfg(unix)]
fn write_python_sources(dir: &Path) {
    write_file(
        dir,
        "pyproject.toml",
        r#"[tool.turbo]
name = "toolchain-scope-python"

[tool.uv.workspace]
members = ["packages/py-app", "packages/py-lib"]
"#,
    );
    write_file(
        dir,
        "packages/py-app/pyproject.toml",
        r#"[project]
name = "py-app"
version = "0.1.0"
requires-python = ">=3.9"
dependencies = ["py-lib"]

[tool.uv.sources]
py-lib = { workspace = true }

[build-system]
requires = ["uv_build>=0.8,<2"]
build-backend = "uv_build"
"#,
    );
    write_file(dir, "packages/py-app/src/py_app/__init__.py", "VALUE = 1\n");
    write_file(
        dir,
        "packages/py-lib/pyproject.toml",
        r#"[project]
name = "py-lib"
version = "0.1.0"
requires-python = ">=3.9"

[build-system]
requires = ["uv_build>=0.8,<2"]
build-backend = "uv_build"
"#,
    );
    write_file(dir, "packages/py-lib/src/py_lib/__init__.py", "VALUE = 1\n");
}

#[cfg(unix)]
fn base_tasks() -> serde_json::Value {
    serde_json::json!({
        "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] },
        "js-only": {}
    })
}

#[cfg(unix)]
fn mixed_turbo_json(tasks: serde_json::Value) -> String {
    let value = serde_json::json!({
        "$schema": "https://turborepo.dev/schema.json",
        "futureFlags": {
            "experimentalCargoWorkspaces": true,
            "experimentalPythonWorkspaces": true,
            "experimentalGoWorkspaces": true,
            "experimentalTaskCommand": true
        },
        "tasks": tasks
    });
    format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
}

#[cfg(unix)]
fn write_mixed_workspace(dir: &Path, tasks: serde_json::Value) {
    write_file(dir, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "toolchain-scope",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/js-app", "packages/js-lib"]
}
"#,
    );
    write_file(dir, "turbo.json", &mixed_turbo_json(tasks));
    write_js_sources(dir);
    write_rust_sources(dir);
    write_go_sources(dir);
    write_python_sources(dir);
}

fn write_rust_workspace(dir: &Path) {
    write_file(dir, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "toolchain-scope-rust-only",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/js-app", "packages/js-lib"]
}
"#,
    );
    write_file(
        dir,
        "turbo.json",
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {
    "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] }
  }
}
"#,
    );
    write_js_sources(dir);
    write_rust_sources(dir);
}

#[cfg(unix)]
fn write_js_dev_go_library_workspace(dir: &Path) {
    write_file(dir, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "toolchain-scope-dev",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/js-dev"]
}
"#,
    );
    write_file(
        dir,
        "turbo.json",
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalGoWorkspaces": true },
  "tasks": {
    "dev": { "cache": false, "persistent": true }
  }
}
"#,
    );
    write_file(
        dir,
        "packages/js-dev/package.json",
        r#"{
  "name": "js-dev",
  "version": "0.0.0",
  "private": true,
  "scripts": {
    "dev": "node -e \"process.stdout.write('dev')\""
  }
}
"#,
    );
    write_file(dir, "go.work", "go 1.22\n\nuse ./packages/go-lib\n");
    write_file(
        dir,
        "packages/go-lib/go.mod",
        "module example.com/lib\n\ngo 1.22\n",
    );
    write_file(
        dir,
        "packages/go-lib/lib.go",
        "package lib\n\nfunc Value() int {\n\treturn 1\n}\n",
    );
}

#[cfg(unix)]
fn write_js_go_version_sensitive_replacement_workspace(dir: &Path) {
    write_file(dir, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "toolchain-scope-version-alias",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/js-app", "packages/js-lib"]
}
"#,
    );
    write_file(
        dir,
        "turbo.json",
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "experimentalGoWorkspaces": true,
    "experimentalTaskCommand": true
  },
  "tasks": {
    "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] }
  }
}
"#,
    );
    write_js_sources(dir);
    write_file(
        dir,
        "go.work",
        "go 1.22\n\nuse (\n\t./apps/go-api\n\t./packages/go-lib\n\t./packages/go-extra\n)\n",
    );
    write_file(
        dir,
        "apps/go-api/go.mod",
        r#"module example.com/api

go 1.22

require (
	example.com/alias v1.0.0
	example.com/remote v1.0.0
)

replace (
	example.com/alias v1.0.0 => ../../packages/go-lib
	example.com/alias v1.2.0 => ../../packages/go-extra
)
"#,
    );
    write_file(
        dir,
        "apps/go-api/main.go",
        "package main\n\nfunc main() {}\n",
    );
    write_file(
        dir,
        "packages/go-lib/go.mod",
        "module example.com/lib\n\ngo 1.22\n",
    );
    write_file(
        dir,
        "packages/go-lib/lib.go",
        "package lib\n\nfunc Value() int {\n\treturn 1\n}\n",
    );
    write_file(
        dir,
        "packages/go-extra/go.mod",
        "module example.com/extra\n\ngo 1.22\n",
    );
    write_file(
        dir,
        "packages/go-extra/extra.go",
        "package extra\n\nfunc Value() int {\n\treturn 2\n}\n",
    );
}

#[cfg(unix)]
fn write_js_dev_go_platform_constrained_workspace(
    dir: &Path,
    filter_using_tasks: bool,
    js_dev_depends_on_go_dev: bool,
) {
    write_file(dir, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "toolchain-scope-dev-constrained",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/js-dev"]
}
"#,
    );
    let mut future_flags = serde_json::json!({
        "experimentalGoWorkspaces": true,
        "experimentalTaskCommand": true
    });
    if filter_using_tasks {
        future_flags["filterUsingTasks"] = serde_json::Value::Bool(true);
    }
    let mut tasks = serde_json::json!({
        "build": {},
        "dev": { "cache": false }
    });
    if js_dev_depends_on_go_dev {
        tasks["js-dev#dev"] = serde_json::json!({ "dependsOn": ["api#dev"] });
    }
    let turbo_json = serde_json::json!({
        "$schema": "https://turborepo.dev/schema.json",
        "futureFlags": future_flags,
        "tasks": tasks
    });
    write_file(
        dir,
        "turbo.json",
        &format!("{}\n", serde_json::to_string_pretty(&turbo_json).unwrap()),
    );
    write_file(
        dir,
        "packages/js-dev/package.json",
        r#"{
  "name": "js-dev",
  "version": "0.0.0",
  "private": true,
  "scripts": {
    "dev": "node -e \"process.stdout.write('dev')\""
  }
}
"#,
    );
    write_file(dir, "go.work", "go 1.22\n\nuse ./packages/go-api\n");
    write_file(
        dir,
        "packages/go-api/go.mod",
        "module example.com/api\n\ngo 1.22\n",
    );
    write_file(
        dir,
        "packages/go-api/lib.go",
        "package lib\n\nfunc Value() int {\n\treturn 1\n}\n",
    );
    write_file(
        dir,
        "packages/go-api/cmd/service/main.go",
        "//go:build integration\n\npackage main\n\nfunc main() {}\n",
    );
}

#[cfg(unix)]
fn setup_mixed_workspace(dir: &Path, tasks: serde_json::Value) {
    write_mixed_workspace(dir, tasks);
    setup::setup_git(dir).unwrap();
}

fn assert_success(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn combined_output(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn task_ids(summary: &serde_json::Value) -> BTreeSet<String> {
    summary["tasks"]
        .as_array()
        .expect("dry-run summary has a tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().expect("taskId").to_string())
        .collect()
}

fn task_hash(summary: &serde_json::Value, task_id: &str) -> String {
    summary["tasks"]
        .as_array()
        .expect("dry-run summary has a tasks array")
        .iter()
        .find(|task| task["taskId"] == task_id)
        .unwrap_or_else(|| panic!("{task_id} missing from dry-run summary"))["hash"]
        .as_str()
        .expect("task hash")
        .to_string()
}

#[cfg(unix)]
fn assert_task_ids(summary: &serde_json::Value, expected: &BTreeSet<String>, context: &str) {
    let actual = task_ids(summary);
    assert_eq!(
        &actual,
        expected,
        "{context}: unexpected task set\nstdout:\n{}",
        serde_json::to_string_pretty(summary).expect("serialize dry-run summary")
    );
}

fn dry_run_task<'a>(summary: &'a serde_json::Value, task_id: &str) -> &'a serde_json::Value {
    summary["tasks"]
        .as_array()
        .expect("dry-run summary has a tasks array")
        .iter()
        .find(|task| task["taskId"] == task_id)
        .unwrap_or_else(|| {
            panic!(
                "{task_id} missing from dry-run summary\nstdout:\n{}",
                serde_json::to_string_pretty(summary).expect("serialize dry-run summary")
            )
        })
}

#[test]
fn shared_package_selectors_expand_once_across_toolchains() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    write_rust_workspace(dir);
    write_file(
        dir,
        "packages/js-app/package.json",
        r#"{
        "name": "rust-app", "scripts": {"build": "echo js"}
    }"#,
    );
    write_file(
        dir,
        "turbo.json",
        r#"{
        "futureFlags": {"experimentalCargoWorkspaces": true},
        "tasks": {
            "rust-app#build": {"cache": false, "env": ["SHARED"]},
            "rust:rust-app#build": {"cache": true},
            "js-lib#build": {"dependsOn": ["rust-app#build"]},
            "javascript:js-lib#js-only": {"dependsOn": ["javascript:rust-app#build"]}
        }
    }"#,
    );
    setup::setup_git(dir).unwrap();
    let run = |args: &[&str]| {
        let output = crate::common::run_turbo(dir, &[&["run"][..], args, &["--dry=json"]].concat());
        assert_success(&output, &args.join(" "));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let both = BTreeSet::from([
        "javascript:rust-app#build".to_string(),
        "rust:rust-app#build".to_string(),
    ]);
    let summary = run(&["rust-app#build"]);
    assert_eq!(task_ids(&summary), both);
    assert_eq!(task_ids(&run(&["build", "--filter=rust-app"])), both);
    for (id, cache) in [
        ("javascript:rust-app#build", false),
        ("rust:rust-app#build", true),
    ] {
        let definition = &dry_run_task(&summary, id)["resolvedTaskDefinition"];
        assert_eq!(definition["cache"], cache);
        assert!(
            definition["env"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key == "SHARED")
        );
    }
    for (selector, id) in [
        ("javascript:rust-app", "javascript:rust-app#build"),
        ("rust:rust-app", "rust:rust-app#build"),
    ] {
        let only = BTreeSet::from([id.to_string()]);
        assert_eq!(task_ids(&run(&[&format!("{selector}#build")])), only);
        assert_eq!(
            task_ids(&run(&["build", &format!("--filter={selector}")])),
            only
        );
    }
    let summary = run(&["js-lib#build"]);
    assert_eq!(
        dry_run_task(&summary, "js-lib#build")["dependencies"],
        serde_json::json!(["javascript:rust-app#build", "rust:rust-app#build"])
    );
    let summary = run(&["javascript:js-lib#js-only"]);
    assert_eq!(
        dry_run_task(&summary, "js-lib#js-only")["dependencies"],
        serde_json::json!(["javascript:rust-app#build"])
    );
}

#[cfg(unix)]
mod spy {
    use std::{
        ffi::OsString,
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    use super::SPY_LOG_ENV;

    pub(super) const NATIVE_TOOLS: &[&str] = &["cargo", "rustc", "go", "uv", "python", "python3"];
    pub(super) const CARGO: &[&str] = &["cargo", "rustc"];
    pub(super) const GO: &[&str] = &["go"];
    pub(super) const PYTHON: &[&str] = &["uv", "python", "python3"];
    pub(super) fn all_tools() -> Vec<&'static str> {
        let mut tools = NATIVE_TOOLS.to_vec();
        tools.extend_from_slice(&["npm", "npx", "node", "yarn", "pnpm", "bun"]);
        tools
    }

    pub(super) struct ToolchainSpy {
        dir: tempfile::TempDir,
        log: PathBuf,
    }

    impl ToolchainSpy {
        pub(super) fn new(tools: &[&str]) -> Self {
            let dir = tempfile::tempdir().expect("spy directory");
            let log = dir.path().join("invocations.log");
            for tool in tools {
                let script = dir.path().join(tool);
                fs::write(
                    &script,
                    format!(
                        "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> \"${}\"\nexit 1\n",
                        SPY_LOG_ENV
                    ),
                )
                .expect("write spy script");
                fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
                    .expect("make spy executable");
            }
            Self { dir, log }
        }

        pub(super) fn path_env(&self) -> OsString {
            let current = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![self.dir.path().to_path_buf()];
            paths.extend(std::env::split_paths(&current));
            std::env::join_paths(paths).expect("PATH can include the spy directory")
        }

        pub(super) fn log_path(&self) -> &Path {
            &self.log
        }

        pub(super) fn invocations(&self) -> Vec<String> {
            match fs::read_to_string(&self.log) {
                Ok(contents) => contents.lines().map(str::to_string).collect(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => panic!("failed to read spy log: {error}"),
            }
        }

        pub(super) fn assert_no_invocations(&self, output: &std::process::Output, context: &str) {
            let invocations = self.invocations();
            assert!(
                invocations.is_empty(),
                "{context}: expected no toolchain subprocesses, but saw \
                 {invocations:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        pub(super) fn assert_invoked(
            &self,
            tool: &str,
            output: &std::process::Output,
            context: &str,
        ) {
            let invocations = self.invocations();
            assert!(
                invocations.iter().any(|line| line.contains(tool)),
                "{context}: expected the selected toolchain to be invoked via {tool:?}, but saw \
                 {invocations:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[cfg(unix)]
use spy::ToolchainSpy;

#[cfg(unix)]
fn spy_run(dir: &Path, args: &[&str], spy: &ToolchainSpy) -> std::process::Output {
    let path = spy.path_env();
    let path = path.to_string_lossy();
    let log = spy.log_path().to_string_lossy();
    crate::common::run_turbo_with_env(
        dir,
        args,
        &[("PATH", path.as_ref()), (SPY_LOG_ENV, log.as_ref())],
    )
}

#[cfg(unix)]
#[test]
fn external_npm_dependency_matching_go_name_stays_external() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();
    write_file(root, ".gitignore", ".turbo\nnode_modules\ndist\n");
    write_file(
        root,
        "package.json",
        r#"{
          "name": "external-npm-with-go",
          "private": true,
          "packageManager": "npm@10.5.0",
          "workspaces": ["packages/js-app", "packages/js-lib"]
        }"#,
    );
    write_file(
        root,
        "turbo.json",
        r#"{
          "futureFlags": { "experimentalGoWorkspaces": true },
          "tasks": { "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] } }
        }"#,
    );
    write_js_sources(root);
    let app_manifest_path = root.join("packages/js-app/package.json");
    let mut app_manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&app_manifest_path).unwrap()).unwrap();
    app_manifest["dependencies"]["chalk"] = serde_json::json!("*");
    fs::write(
        app_manifest_path,
        serde_json::to_vec_pretty(&app_manifest).unwrap(),
    )
    .unwrap();
    write_file(root, "go.work", "go 1.22\n\nuse ./tools/go-chalk\n");
    write_file(
        root,
        "tools/go-chalk/go.mod",
        "module example.com/other-chalk\n\ngo 1.22\n",
    );
    write_file(root, "tools/go-chalk/chalk.go", "package chalk\n");

    let mut lockfile = serde_json::json!({
        "name": "external-npm-with-go",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": {
                "name": "external-npm-with-go",
                "workspaces": ["packages/js-app", "packages/js-lib"]
            },
            "packages/js-app": {
                "version": "0.0.0",
                "dependencies": { "js-lib": "0.0.0", "chalk": "*" }
            },
            "packages/js-lib": { "version": "0.0.0" },
            "node_modules/js-app": { "resolved": "packages/js-app", "link": true },
            "node_modules/js-lib": { "resolved": "packages/js-lib", "link": true },
            "node_modules/chalk": {
                "version": "5.3.0",
                "resolved": "https://registry.npmjs.org/chalk/-/chalk-5.3.0.tgz"
            }
        }
    });
    let lockfile_path = root.join("package-lock.json");
    fs::write(
        &lockfile_path,
        serde_json::to_vec_pretty(&lockfile).unwrap(),
    )
    .unwrap();
    setup::setup_git(root).unwrap();
    let spy = ToolchainSpy::new(&spy::all_tools());
    let run = |context: &str| {
        let output = spy_run(
            root,
            &["run", "build", "--filter=js-app", "--dry-run=json"],
            &spy,
        );
        spy.assert_no_invocations(&output, context);
        assert_success(&output, context);
        let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_task_ids(
            &summary,
            &BTreeSet::from(["js-app#build".to_string(), "js-lib#build".to_string()]),
            context,
        );
        assert_eq!(
            dry_run_task(&summary, "js-app#build")["dependencies"],
            serde_json::json!(["js-lib#build"]),
            "{context}: npm chalk must not become an internal Go dependency"
        );
        summary
    };
    let baseline = run("npm chalk with a differently named Go scope");

    write_file(
        root,
        "tools/go-chalk/go.mod",
        "module example.com/chalk\n\ngo 1.22\n",
    );
    let overlapping = run("npm chalk with a Go scope also named chalk");
    assert_eq!(
        task_hash(&baseline, "js-app#build"),
        task_hash(&overlapping, "js-app#build")
    );
    let external_hash = |summary: &serde_json::Value| {
        dry_run_task(summary, "js-app#build")["hashOfExternalDependencies"]
            .as_str()
            .expect("JavaScript external dependency hash")
            .to_string()
    };
    assert_eq!(external_hash(&baseline), external_hash(&overlapping));

    lockfile["packages"]["node_modules/chalk"]["version"] = serde_json::json!("5.4.1");
    lockfile["packages"]["node_modules/chalk"]["resolved"] =
        serde_json::json!("https://registry.npmjs.org/chalk/-/chalk-5.4.1.tgz");
    fs::write(
        &lockfile_path,
        serde_json::to_vec_pretty(&lockfile).unwrap(),
    )
    .unwrap();
    let changed = run("updated npm chalk resolution with a Go scope also named chalk");
    assert_ne!(
        external_hash(&overlapping),
        external_hash(&changed),
        "npm resolution must still be hashed"
    );
    assert_ne!(
        task_hash(&overlapping, "js-app#build"),
        task_hash(&changed, "js-app#build")
    );
    assert_eq!(
        task_hash(&overlapping, "js-lib#build"),
        task_hash(&changed, "js-lib#build"),
        "a lockfile change outside js-lib's dependency closure must not invalidate it"
    );
}

#[cfg(unix)]
#[test]
fn real_js_execution_never_invokes_native_toolchains() {
    if !crate::common::require_tool("node") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());
    let spy = ToolchainSpy::new(spy::NATIVE_TOOLS);

    let output = spy_run(tempdir.path(), &["run", "build", "--filter=js-app"], &spy);
    assert_success(&output, "real JavaScript build");
    assert!(
        tempdir.path().join("packages/js-app/dist").is_dir(),
        "the JavaScript build must actually execute"
    );
    spy.assert_no_invocations(&output, "real JavaScript execution");
}

#[cfg(unix)]
#[test]
fn js_only_filter_succeeds_with_remote_sensitive_go_replacements() {
    if !crate::common::require_tool("node") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    write_js_go_version_sensitive_replacement_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();
    let spy = ToolchainSpy::new(spy::NATIVE_TOOLS);

    let output = spy_run(tempdir.path(), &["run", "build", "--filter=js-app"], &spy);
    assert_success(
        &output,
        "JavaScript-only build over a version-sensitive Go graph",
    );
    assert!(
        tempdir.path().join("packages/js-app/dist").is_dir(),
        "the cold-cache JavaScript build must actually execute"
    );
    spy.assert_no_invocations(
        &output,
        "JavaScript-only filter with remote-sensitive replacements",
    );
}

#[cfg(unix)]
#[test]
fn selected_cargo_task_invokes_cargo() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());
    let spy = ToolchainSpy::new(spy::CARGO);

    let output = spy_run(
        tempdir.path(),
        &["run", "build", "--filter=rust-app", "--dry-run=json"],
        &spy,
    );
    spy.assert_invoked("cargo", &output, "Rust task selection");
}

#[cfg(unix)]
#[test]
fn selected_go_task_requires_a_usable_go_executable() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());
    let spy = ToolchainSpy::new(spy::GO);

    let output = spy_run(
        tempdir.path(),
        &["run", "build", "--filter=api", "--dry-run=json"],
        &spy,
    );
    let combined = combined_output(&output);
    spy.assert_invoked("go", &output, "Go task selection");
    assert!(
        !output.status.success(),
        "selecting a Go task must not silently succeed without a usable `go`:\n{combined}"
    );
    assert!(
        combined.contains("`go work edit -json` failed"),
        "an unusable `go` must surface the ordinary Go toolchain error, not a planning \
         refusal:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn selected_python_task_invokes_uv() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());
    let spy = ToolchainSpy::new(spy::PYTHON);

    let output = spy_run(
        tempdir.path(),
        &["run", "build", "--filter=py-app", "--dry-run=json"],
        &spy,
    );
    spy.assert_invoked("uv", &output, "Python task selection");
}

#[cfg(unix)]
#[test]
fn cross_language_task_dependency_loads_the_native_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(
        tempdir.path(),
        serde_json::json!({
            "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] },
            "js-only": {},
            "js-app#build": { "dependsOn": ["^build", "api#build"] }
        }),
    );
    let spy = ToolchainSpy::new(spy::GO);

    let output = spy_run(
        tempdir.path(),
        &["run", "build", "--filter=js-app", "--dry-run=json"],
        &spy,
    );
    spy.assert_invoked("go", &output, "cross-language task dependency");
    assert!(
        !output.status.success(),
        "the pulled-in Go owner must be loaded even for a JavaScript-only filter:\n{}",
        combined_output(&output)
    );
}

#[cfg(unix)]
#[test]
fn cross_language_task_dependency_appears_in_the_selected_graph() {
    if !crate::common::require_tool("go") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(
        tempdir.path(),
        serde_json::json!({
            "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] },
            "js-only": {},
            "js-app#build": { "dependsOn": ["^build", "api#build"] }
        }),
    );

    let output = crate::common::run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=js-app", "--dry-run=json"],
    );
    assert_success(&output, "cross-language dry run");
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let ids = task_ids(&summary);
    let combined = combined_output(&output);
    assert!(ids.contains("js-app#build"), "ids: {ids:?}\n{combined}");
    assert!(
        ids.contains("api#build"),
        "explicit task dependency must join the JavaScript selection: {ids:?}\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn constrained_go_module_build_selection_retains_the_real_command() {
    if !crate::common::require_tool("go") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_platform_constrained_workspace(tempdir.path(), false, false);
    setup::setup_git(tempdir.path()).unwrap();

    let output = crate::common::run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=api", "--dry-run=json"],
    );
    assert_success(&output, "explicit native build selection");
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let combined = combined_output(&output);
    assert!(
        task_ids(&summary).contains("api#build"),
        "the native build task must be selected: {:?}\n{combined}",
        task_ids(&summary)
    );
    let task = dry_run_task(&summary, "api#build");
    assert_eq!(
        task["command"], "go build ./...",
        "the library build must retain its real command shape\n{combined}"
    );
    assert_eq!(
        task["resolvedTaskDefinition"]["cache"], false,
        "a library build produces no tracked output, so it stays uncached\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn constrained_go_module_dev_selection_resolves_build_tags_with_go() {
    if !crate::common::require_tool("go") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_platform_constrained_workspace(tempdir.path(), false, false);
    setup::setup_git(tempdir.path()).unwrap();

    let output = crate::common::run_turbo(
        tempdir.path(),
        &["run", "dev", "--filter=api", "--dry-run=json"],
    );
    assert_success(
        &output,
        "native dev selection over a build-tag-constrained module",
    );
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let combined = combined_output(&output);
    let dev = dry_run_task(&summary, "api#dev");
    assert_eq!(
        dev["command"], "<NONEXISTENT>",
        "actual `go` must resolve the build tags: the constrained main never counts under default \
         tags, so the module's dev stays commandless\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn constrained_go_module_dev_selection_demands_a_usable_go_executable() {
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_platform_constrained_workspace(tempdir.path(), false, false);
    setup::setup_git(tempdir.path()).unwrap();
    let spy = ToolchainSpy::new(spy::GO);

    let output = spy_run(
        tempdir.path(),
        &["run", "dev", "--filter=api", "--dry-run=json"],
        &spy,
    );
    let combined = combined_output(&output);
    spy.assert_invoked("go", &output, "native dev selection");
    assert!(
        !output.status.success(),
        "a dev selection whose owner cannot run must fail:\n{combined}"
    );
    assert!(
        combined.contains("`go work edit -json` failed"),
        "the failure must be the ordinary Go toolchain error, not a planning refusal:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn cross_language_dev_dependency_loads_the_go_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_platform_constrained_workspace(tempdir.path(), true, true);
    setup::setup_git(tempdir.path()).unwrap();
    let spy = ToolchainSpy::new(spy::GO);

    let output = spy_run(
        tempdir.path(),
        &["run", "dev", "--filter=js-dev", "--dry-run=json"],
        &spy,
    );
    let combined = combined_output(&output);
    spy.assert_invoked("go", &output, "cross-language dev dependency");
    assert!(
        !output.status.success(),
        "the demanded Go owner must be loaded even for a JavaScript-only filter:\n{combined}"
    );
    assert!(
        combined.contains("`go work edit -json` failed"),
        "the failure must be the ordinary Go toolchain error, not a planning refusal:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn unqualified_dev_query_loads_the_go_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_library_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();
    let spy = ToolchainSpy::new(spy::GO);

    let output = spy_run(tempdir.path(), &["run", "dev", "--dry-run=json"], &spy);
    let combined = combined_output(&output);
    spy.assert_invoked("go", &output, "unqualified dev query");
    assert!(
        !output.status.success(),
        "an unqualified query whose contributor cannot run must fail:\n{combined}"
    );
    assert!(
        combined.contains("`go work edit -json` failed"),
        "the failure must be the ordinary Go toolchain error, not a planning refusal:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn unqualified_task_query_may_load_every_native_contributor() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());
    let spy = ToolchainSpy::new(spy::NATIVE_TOOLS);

    let output = spy_run(tempdir.path(), &["run", "js-only", "--dry-run=json"], &spy);
    let combined = combined_output(&output);
    let invocations = spy.invocations();
    assert!(
        !invocations.is_empty(),
        "an unqualified query may load every native contributor, so a native toolchain must have \
         been consulted, but saw {invocations:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "the failing native spy must fail the run with its ordinary toolchain error:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn affected_query_loads_the_go_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_library_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();
    crate::common::git(tempdir.path(), &["checkout", "-b", "feature"]);
    write_file(
        tempdir.path(),
        "packages/js-dev/src/index.js",
        "module.exports = 1;\n",
    );
    crate::common::git(tempdir.path(), &["add", "."]);
    crate::common::git(
        tempdir.path(),
        &["commit", "-m", "change js-dev", "--quiet"],
    );

    let spy = ToolchainSpy::new(spy::GO);
    let output = spy_run(
        tempdir.path(),
        &["run", "dev", "--affected", "--dry-run=json"],
        &spy,
    );
    let combined = combined_output(&output);
    spy.assert_invoked(
        "go",
        &output,
        "affected query over a JavaScript-only change",
    );
    assert!(
        !output.status.success(),
        "the failing native spy must fail the run with its ordinary toolchain error:\n{combined}"
    );
}

#[cfg(unix)]
#[test]
fn unqualified_missing_task_fails_after_loading_real_native_metadata() {
    if !crate::common::require_tool("go") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    write_js_dev_go_library_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();

    let output =
        crate::common::run_turbo(tempdir.path(), &["run", "doesnotexist", "--filter=js-dev"]);
    let combined = combined_output(&output);
    assert!(
        !output.status.success(),
        "an unknown unqualified task must fail once the catalogue is answered exactly:\n{combined}"
    );
    assert!(
        combined.contains("Could not find task `doesnotexist` in project"),
        "expected the ordinary missing-task diagnostic after real native metadata \
         loaded:\n{combined}"
    );
}

#[test]
fn unchanged_js_task_hash_is_stable_with_a_selected_rust_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    write_rust_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();

    let js_only = crate::common::run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=js-lib", "--dry-run=json"],
    );
    assert_success(&js_only, "JS-only dry run");
    let js_only: serde_json::Value = serde_json::from_slice(&js_only.stdout).unwrap();
    let baseline = task_hash(&js_only, "js-lib#build");

    let with_rust = crate::common::run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=js-lib",
            "--filter=rust-app",
            "--dry-run=json",
        ],
    );
    assert_success(&with_rust, "JS+Rust dry run");
    let with_rust: serde_json::Value = serde_json::from_slice(&with_rust.stdout).unwrap();
    assert!(
        task_ids(&with_rust).contains("rust-app#build"),
        "the Rust owner must be selected: {:?}",
        task_ids(&with_rust)
    );
    assert_eq!(
        task_hash(&with_rust, "js-lib#build"),
        baseline,
        "an unchanged JavaScript task hash must not change when a Rust owner is loaded"
    );
}

#[cfg(unix)]
#[test]
fn unchanged_js_task_hash_is_stable_with_a_selected_go_owner() {
    if !crate::common::require_tool("go") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    setup_mixed_workspace(tempdir.path(), base_tasks());

    let js_only = crate::common::run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=js-lib", "--dry-run=json"],
    );
    assert_success(&js_only, "JS-only dry run");
    let js_only: serde_json::Value = serde_json::from_slice(&js_only.stdout).unwrap();
    let baseline = task_hash(&js_only, "js-lib#build");

    let with_go = crate::common::run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=js-lib",
            "--filter=api",
            "--dry-run=json",
        ],
    );
    assert_success(&with_go, "JS+Go dry run");
    let with_go: serde_json::Value = serde_json::from_slice(&with_go.stdout).unwrap();
    assert!(
        task_ids(&with_go).contains("api#build"),
        "the Go owner must be selected: {:?}",
        task_ids(&with_go)
    );
    assert_eq!(
        task_hash(&with_go, "js-lib#build"),
        baseline,
        "an unchanged JavaScript task hash must not change when a Go owner is loaded"
    );
}

#[test]
fn unchanged_js_task_hash_with_partial_rust_resolution() {
    let tempdir = tempfile::tempdir().unwrap();
    write_rust_workspace(tempdir.path());
    write_file(
        tempdir.path(),
        "Cargo.lock",
        r#"version = 4

[[package]]
name = "rust-app"
version = "0.1.0"
dependencies = [
 "rust-lib",
]

[[package]]
name = "rust-lib"
version = "0.2.0"
"#,
    );
    setup::setup_git(tempdir.path()).unwrap();

    let js_only = crate::common::run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=js-lib", "--dry-run=json"],
    );
    assert_success(&js_only, "JS-only dry run with an invalid Rust lock");
    let js_only: serde_json::Value = serde_json::from_slice(&js_only.stdout).unwrap();
    let baseline = task_hash(&js_only, "js-lib#build");

    let co_output = crate::common::run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=js-lib",
            "--filter=rust-app",
            "--dry-run=json",
        ],
    );
    assert_success(
        &co_output,
        "co-selection must tolerate the invalid lock via a Partial resolution",
    );
    let combined = combined_output(&co_output);
    let co_selected: serde_json::Value = serde_json::from_slice(&co_output.stdout).unwrap();
    assert!(
        task_ids(&co_selected).contains("rust-app#build"),
        "the Rust owner must be selected: {:?}\n{combined}",
        task_ids(&co_selected)
    );
    assert_eq!(
        task_hash(&co_selected, "js-lib#build"),
        baseline,
        "a Partial Rust resolution must not move the JavaScript task's hash: consumer-scoped \
         fallbacks preserve JavaScript-owned behavior"
    );
    assert!(
        !task_hash(&co_selected, "rust-app#build").is_empty(),
        "the Partial Rust task must still be selected and hashed\n{combined}"
    );
}

#[test]
fn non_run_command_discovers_native_packages() {
    if !crate::common::require_tool("cargo") {
        return;
    }
    let tempdir = tempfile::tempdir().unwrap();
    write_rust_workspace(tempdir.path());
    setup::setup_git(tempdir.path()).unwrap();

    let output = crate::common::run_turbo(tempdir.path(), &["ls", "--output", "json"]);
    assert_success(&output, "turbo ls");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("ls emits JSON");
    let names: BTreeSet<String> = json["packages"]["items"]
        .as_array()
        .expect("packages items")
        .iter()
        .map(|item| item["name"].as_str().expect("package name").to_string())
        .collect();
    assert!(names.contains("rust-app"), "names: {names:?}");
    assert!(names.contains("rust-lib"), "names: {names:?}");
}
