#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};

use crate::common::{git, run_turbo, run_turbo_with_env};

fn lockfile(version: &str, later: bool) -> String {
    let specifier = if later { "^2.0.0" } else { "^1.0.0" };
    let b = if later {
        "    dependencies:\n      bar:\n        specifier: 1.0.0\n        version: 1.0.0\n"
    } else {
        "    {}\n"
    };
    let extra = if later {
        "  bar@1.0.0:\n    resolution: {integrity: sha512-bar}\n  baz@1.0.0:\n    resolution: \
         {integrity: sha512-baz}\n"
    } else {
        ""
    };
    let snapshot = if later {
        "  bar@1.0.0:\n    dependencies:\n      baz: 1.0.0\n  baz@1.0.0: {}\n"
    } else {
        ""
    };
    format!(
        "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\n  packages/a:\n    dependencies:\n      \
         foo:\n        specifier: '{specifier}'\n        version: {version}\n  packages/b:\n{b}  \
         packages/app:\n    dependencies:\n      a:\n        specifier: workspace:*\n        \
         version: link:../a\npackages:\n  foo@{version}:\n    resolution: {{integrity: \
         sha512-foo}}\n{extra}snapshots:\n  foo@{version}: {{}}\n{snapshot}"
    )
}

fn revision(root: &Path) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn query_names(root: &Path, base: &str, head: Option<&str>) -> Vec<String> {
    let mut args = vec!["query", "affected", "--packages", "--base", base];
    if let Some(head) = head {
        args.extend(["--head", head]);
    }
    let output = run_turbo(root, &args);
    assert!(
        output.status.success(),
        "{}",
        crate::common::combined_output(&output)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    data["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn explicit_head_lockfile_comparison_is_independent_of_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a", "b", "app"] {
        fs::create_dir_all(root.join("packages").join(name)).unwrap();
    }
    fs::write(
        root.join("package.json"),
        json!({"name":"root","private":true,"packageManager":"pnpm@11.22.0"}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n",
    )
    .unwrap();
    fs::write(
        root.join("turbo.json"),
        json!({"agentGuidance":false,"tasks":{"build":{"dependsOn":["^build"]}}}).to_string(),
    )
    .unwrap();
    for (name, deps) in [
        ("a", json!({"foo":"^1.0.0"})),
        ("b", json!({})),
        ("app", json!({"a":"workspace:*"})),
    ] {
        fs::write(root.join("packages").join(name).join("package.json"), json!({"name":name,"version":"1.0.0","dependencies":deps,"scripts":{"build":"echo build"}}).to_string()).unwrap();
    }
    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.0.0", false)).unwrap();
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    git(root, &["config", "user.email", "turbo-test@example.com"]);
    git(root, &["config", "user.name", "Turbo Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    let base = revision(root);
    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.1.0", false)).unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "A: update a transitive resolution",
        ],
    );
    let head = revision(root);
    for (name, deps) in [
        ("a", json!({"foo":"^2.0.0"})),
        ("b", json!({"bar":"1.0.0"})),
    ] {
        fs::write(root.join("packages").join(name).join("package.json"), json!({"name":name,"version":"1.0.0","dependencies":deps,"scripts":{"build":"echo build"}}).to_string()).unwrap();
    }
    fs::write(root.join("pnpm-lock.yaml"), lockfile("2.0.0", true)).unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "B: change later package declarations",
        ],
    );
    let later = revision(root);
    assert!(query_names(root, &base, None).contains(&"b".to_string()));
    for checkout in [&later, &head] {
        git(root, &["checkout", "--quiet", "--detach", checkout]);
        assert_eq!(query_names(root, &base, Some(&head)), ["//", "a", "app"]);
        let output = run_turbo_with_env(
            root,
            &["run", "build", "--affected", "--dry=json"],
            &[("TURBO_SCM_BASE", &base), ("TURBO_SCM_HEAD", &head)],
        );
        assert!(
            output.status.success(),
            "{}",
            crate::common::combined_output(&output)
        );
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        let tasks: Vec<_> = data["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["taskId"].as_str().unwrap())
            .collect();
        assert_eq!(tasks, ["a#build", "app#build"]);
    }
    // A newer local lockfile must not introduce B-only dependencies at A.
    fs::write(root.join("pnpm-lock.yaml"), lockfile("2.0.0", true)).unwrap();
    assert_eq!(query_names(root, &base, Some(&head)), ["//", "a", "app"]);
    // Machine-local settings unrelated to resolution must not force all packages.
    fs::write(root.join(".npmrc"), "script-shell=bash\n").unwrap();
    assert_eq!(query_names(root, &base, Some(&head)), ["//", "a", "app"]);
    fs::remove_file(root.join(".npmrc")).unwrap();

    // A clean head checkout with an ignored resolution setting must not take
    // the fast path, which would parse with configuration head never had.
    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.1.0", false)).unwrap();
    fs::write(root.join(".git").join("info").join("exclude"), ".npmrc\n").unwrap();
    fs::write(root.join(".npmrc"), "link-workspace-packages=true\n").unwrap();
    assert_eq!(
        query_names(root, &base, Some(&head)),
        ["//", "a", "app", "b"]
    );
    fs::remove_file(root.join(".npmrc")).unwrap();
    assert_eq!(query_names(root, &base, Some(&head)), ["//", "a", "app"]);

    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.1.0", false)).unwrap();
    git(root, &["checkout", "--quiet", "--detach", &later]);
    let dirty = lockfile("2.0.0", true)
        .replace("baz@1.0.0", "baz@1.0.1")
        .replace("baz: 1.0.0", "baz: 1.0.1");
    for staged in [false, true] {
        fs::write(root.join("pnpm-lock.yaml"), &dirty).unwrap();
        if staged {
            git(root, &["add", "pnpm-lock.yaml"]);
        }
        assert_eq!(query_names(root, &later, Some(&later)), ["//", "b"]);
        // An explicit ref-to-ref filter ignores local edits, including staged edits.
        let filter = format!("--filter=[{later}...{later}]");
        let committed = run_turbo(root, &["run", "build", &filter, "--dry=json"]);
        assert!(
            committed.status.success(),
            "{}",
            crate::common::combined_output(&committed)
        );
        let data: Value = serde_json::from_slice(&committed.stdout).unwrap();
        assert!(data["tasks"].as_array().unwrap().is_empty());
        for (start, end, expected) in [
            (&later, &later, vec!["b#build"]),
            (&base, &head, vec!["a#build", "app#build", "b#build"]),
        ] {
            let output = run_turbo_with_env(
                root,
                &["run", "build", "--affected", "--dry=json"],
                &[("TURBO_SCM_BASE", start), ("TURBO_SCM_HEAD", end)],
            );
            assert!(
                output.status.success(),
                "staged={staged}: {}",
                crate::common::combined_output(&output)
            );
            let data: Value = serde_json::from_slice(&output.stdout).unwrap();
            let tasks: Vec<_> = data["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| task["taskId"].as_str().unwrap())
                .collect();
            assert_eq!(tasks, expected, "staged={staged}, base={start}, head={end}");
        }
        git(
            root,
            &["restore", "--staged", "--worktree", "pnpm-lock.yaml"],
        );
    }
}

fn uv_lockfile(six: &str, sdist: &str, wheel: &str) -> String {
    format!(
        r#"version = 1
revision = 5
requires-python = ">=3.10"

[manifest]
members = [
    "a",
    "b",
    "c",
]

[[package]]
name = "a"
version = "0.1.0"
source = {{ editable = "packages/a" }}
dependencies = [
    {{ name = "six" }},
]

[package.metadata]
requires-dist = [{{ name = "six", specifier = ">=1.16" }}]

[[package]]
name = "b"
version = "0.1.0"
source = {{ virtual = "packages/b" }}
dependencies = [
    {{ name = "a" }},
]

[package.metadata]
requires-dist = [{{ name = "a", editable = "packages/a" }}]

[[package]]
name = "c"
version = "0.1.0"
source = {{ virtual = "packages/c" }}

[[package]]
name = "six"
version = "{six}"
source = {{ registry = "https://pypi.org/simple" }}
sdist = {{ url = "https://files.pythonhosted.org/packages/{sdist}" }}
wheels = [
    {{ url = "https://files.pythonhosted.org/packages/{wheel}" }},
]
"#
    )
}

/// Without a JavaScript package manager there is no ignored JavaScript
/// resolution configuration to compare, so a clean checkout of the head ref
/// must keep lockfile changes scoped instead of marking every package changed.
/// A uv workspace stands in for any repository without a JavaScript package
/// manager; it runs offline from an inline lockfile.
#[test]
fn explicit_head_scopes_lockfile_changes_without_javascript_package_manager() {
    let available = which::which("uv").is_ok();
    if !available {
        eprintln!("skipping: uv is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("pyproject.toml"),
        "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("turbo.json"),
        json!({
            "agentGuidance": false,
            "futureFlags": {"experimentalPythonWorkspaces": true},
            "tasks": {"check": {}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join(".gitignore"), ".venv\n").unwrap();
    for (name, extra) in [
        ("a", "dependencies = [\"six>=1.16\"]\n"),
        (
            "b",
            "dependencies = [\"a\"]\n\n[tool.uv.sources]\na = { workspace = true }\n",
        ),
        ("c", ""),
    ] {
        let package = root.join("packages").join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("pyproject.toml"),
            format!(
                "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\nrequires-python = \
                 \">=3.10\"\n{extra}"
            ),
        )
        .unwrap();
    }
    fs::write(
        root.join("uv.lock"),
        uv_lockfile(
            "1.16.0",
            "six-1.16.0.tar.gz",
            "six-1.16.0-py2.py3-none-any.whl",
        ),
    )
    .unwrap();
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    git(root, &["config", "user.email", "turbo-test@example.com"]);
    git(root, &["config", "user.name", "Turbo Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    let base = revision(root);
    fs::write(
        root.join("uv.lock"),
        uv_lockfile(
            "1.17.0",
            "six-1.17.0.tar.gz",
            "six-1.17.0-py2.py3-none-any.whl",
        ),
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "update six"]);
    let head = revision(root);

    let expected = ["a", "acme", "b"];
    assert_eq!(query_names(root, &base, None), expected);
    assert_eq!(query_names(root, &base, Some(&head)), expected);
    assert_eq!(query_names(root, &base, Some("HEAD")), expected);

    let output = run_turbo_with_env(
        root,
        &["run", "check", "--affected", "--dry=json"],
        &[("TURBO_SCM_BASE", &base), ("TURBO_SCM_HEAD", &head)],
    );
    assert!(
        output.status.success(),
        "{}",
        crate::common::combined_output(&output)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks: Vec<_> = data["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap())
        .collect();
    assert_eq!(tasks, ["a#check", "b#check"]);
}
