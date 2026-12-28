#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashSet, fs, path::Path};

use crate::common::{
    combined_output, git, git_commit_staged_if_changed, run_turbo, run_turbo_with_env, setup,
};

const TURBO_JSON_GLOBAL_DEPS: &str = r#"{
  "globalDependencies": ["config.txt"],
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}
"#;

const TURBO_JSON_GLOBAL_INPUTS: &str = r#"{
  "futureFlags": { "globalConfiguration": true },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}
"#;

const TURBO_JSON_GLOBAL_INPUTS_TASK_INPUTS: &str = r#"{
  "futureFlags": {
    "globalConfiguration": true,
    "affectedUsingTaskInputs": true,
    "filterUsingTasks": true
  },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}
"#;

const TURBO_JSON_GLOBAL_INPUTS_JIT: &str = r#"{
  "futureFlags": { "globalConfiguration": true },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "inputs": [{ "mode": "jit", "globs": ["src/**"] }],
      "outputs": []
    }
  }
}
"#;

const TURBO_JSON_GLOBAL_INPUTS_TOPO: &str = r#"{
  "futureFlags": { "globalConfiguration": true },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "dependsOn": ["^build"],
      "outputs": []
    }
  }
}
"#;

fn setup_fixture(dir: &std::path::Path, turbo_json: &str) {
    setup::setup_integration_test(dir, "global_inputs", "npm@10.5.0", false).unwrap();
    fs::write(dir.join("turbo.json"), turbo_json).unwrap();
    git(dir, &["add", "."]);
    git_commit_staged_if_changed(dir, "set turbo config");
}

#[test]
fn test_global_dependencies_cannot_be_excluded_by_task_inputs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_DEPS);

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("FULL TURBO"),
        "expected cache miss on first run, got: {stdout}"
    );

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {stdout}"
    );

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("app-a:build") && combined.contains("cache miss"),
        "expected app-a cache miss, got: {combined}"
    );
    assert!(
        combined.contains("app-b:build") && combined.contains("cache miss"),
        "expected app-b cache miss (negation glob has no effect with globalDependencies), got: \
         {combined}"
    );
}

#[test]
fn test_global_inputs_can_be_excluded_and_affect_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS);

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("FULL TURBO"),
        "expected cache miss on first run, got: {stdout}"
    );

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {stdout}"
    );

    let base_sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(tempdir.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        !combined.contains("FULL TURBO"),
        "expected at least one cache miss, got: {combined}"
    );
    assert!(
        combined.contains("app-a:build") && combined.contains("cache miss"),
        "expected app-a cache miss, got: {combined}"
    );
    assert!(
        combined.contains("app-b:build") && combined.contains("cache hit"),
        "expected app-b cache hit (negation glob works with global.inputs), got: {combined}"
    );

    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change config", "--quiet"],
    );

    let output = run_turbo_with_env(
        tempdir.path(),
        &["build", "--affected", "--output-logs=hash-only"],
        &[("TURBO_SCM_BASE", &base_sha), ("TURBO_SCM_HEAD", "HEAD")],
    );
    assert!(output.status.success());
    let combined = combined_output(&output);

    assert!(
        combined.contains("app-a:build"),
        "expected app-a:build to be affected by global input change, got: {combined}"
    );
    assert!(
        combined.contains("app-b:build"),
        "expected app-b:build to be affected by global input change, got: {combined}"
    );
}

#[test]
fn test_global_inputs_preserves_default_package_file_hashing() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS);

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("cache miss"),
        "expected cache miss on first run, got: {stdout}"
    );

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected cache hit on second run, got: {stdout}"
    );

    fs::write(
        tempdir.path().join("packages/app-a/index.js"),
        "console.log('modified');",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("cache miss"),
        "expected cache miss after package file change (default hashing preserved), got: {stdout}"
    );
}

#[test]
fn test_global_inputs_exclusion_not_defeated_by_phantom_dependency_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS_TOPO);

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let combined = combined_output(&output);
    assert!(
        combined.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {combined}"
    );

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let combined = combined_output(&output);

    assert!(
        combined.contains("app-a:build") && combined.contains("cache miss"),
        "expected app-a cache miss, got: {combined}"
    );
    assert!(
        combined.contains("app-b:build") && combined.contains("cache hit"),
        "expected app-b cache hit (phantom dep should not defeat negation), got: {combined}"
    );
}

#[test]
fn test_global_inputs_invalidate_jit_only_task() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS_JIT);

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let combined = combined_output(&output);
    assert!(
        combined.contains("cache miss"),
        "expected cache miss on first run, got: {combined}"
    );

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let combined = combined_output(&output);
    assert!(
        combined.contains("cache hit"),
        "expected cache hit on second run, got: {combined}"
    );

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["build", "-F", "app-a", "--output-logs=hash-only"],
    );
    assert!(output.status.success());
    let combined = combined_output(&output);
    assert!(
        combined.contains("cache miss"),
        "expected cache miss after changing a global input, got: {combined}"
    );
}

fn head_sha(dir: &Path) -> String {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn dry_run_task_ids(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> HashSet<String> {
    let output = run_turbo_with_env(dir, args, env);
    assert!(
        output.status.success(),
        "turbo {args:?} failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_global_input_exclusions_apply_to_task_level_affected_paths() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS_TASK_INPUTS);
    let base = head_sha(tempdir.path());

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change global input", "--quiet"],
    );

    let expected: HashSet<String> = HashSet::from(["app-a#build".to_string()]);

    let affected = dry_run_task_ids(
        tempdir.path(),
        &["build", "--affected", "--dry=json"],
        &[("TURBO_SCM_BASE", &base), ("TURBO_SCM_HEAD", "HEAD")],
    );
    assert_eq!(
        affected, expected,
        "--affected must apply app-b#build's exclusion of config.txt"
    );

    let filtered = dry_run_task_ids(
        tempdir.path(),
        &["build", &format!("--filter=[{base}]"), "--dry=json"],
        &[],
    );
    assert_eq!(
        filtered, expected,
        "--filter=[<ref>] must apply app-b#build's exclusion of config.txt"
    );

    let query = format!(
        "query {{ affectedTasks(base: \"{base}\") {{ items {{ fullName reason {{ __typename }} }} \
         }} }}"
    );
    let output = run_turbo(tempdir.path(), &["query", &query]);
    assert!(
        output.status.success(),
        "affected query failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    let queried: HashSet<&str> = items
        .iter()
        .map(|item| item["fullName"].as_str().unwrap())
        .collect();
    assert_eq!(
        queried,
        HashSet::from(["app-a#build"]),
        "affectedTasks must apply app-b#build's exclusion of config.txt"
    );
    let app_a = items
        .iter()
        .find(|item| item["fullName"] == "app-a#build")
        .expect("app-a#build should be affected");
    assert_eq!(
        app_a["reason"]["__typename"], "TaskFileChanged",
        "config.txt is app-a#build's input file, not a global dependency: {items:?}"
    );
}

#[test]
fn test_global_input_exclusion_keeps_lockfile_affectedness() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();
    fs::create_dir_all(root.join("packages/a")).unwrap();
    fs::create_dir_all(root.join("packages/b")).unwrap();
    fs::write(
        root.join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"pnpm@11.22.0"}"#,
    )
    .unwrap();
    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n",
    )
    .unwrap();
    fs::write(
        root.join("turbo.json"),
        TURBO_JSON_GLOBAL_INPUTS_TASK_INPUTS,
    )
    .unwrap();
    fs::write(root.join("config.txt"), "v1\n").unwrap();
    for (name, deps) in [("a", r#""foo":"^1.0.0""#), ("b", r#""bar":"1.0.0""#)] {
        fs::write(
            root.join("packages").join(name).join("package.json"),
            format!(
                r#"{{"name":"{name}","version":"1.0.0","dependencies":{{{deps}}},"scripts":{{"build":"echo build"}}}}"#
            ),
        )
        .unwrap();
    }
    fs::write(
        root.join("packages/b/turbo.json"),
        r#"{"extends":["//"],"tasks":{"build":{"inputs":["$TURBO_DEFAULT$","!$TURBO_ROOT$/config.txt"]}}}"#,
    )
    .unwrap();
    let lockfile = |bar: &str| {
        format!(
            "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\n  packages/a:\n    dependencies:\n      \
             foo:\n        specifier: ^1.0.0\n        version: 1.0.0\n  packages/b:\n    \
             dependencies:\n      bar:\n        specifier: 1.0.0\n        version: {bar}\npackages:\n  \
             foo@1.0.0:\n    resolution: {{integrity: sha512-foo}}\n  bar@{bar}:\n    resolution: \
             {{integrity: sha512-bar}}\nsnapshots:\n  foo@1.0.0: {{}}\n  bar@{bar}: {{}}\n"
        )
    };
    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.0.0")).unwrap();
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    git(root, &["config", "user.email", "turbo-test@example.com"]);
    git(root, &["config", "user.name", "Turbo Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    let base = head_sha(root);

    fs::write(root.join("config.txt"), "v2\n").unwrap();
    fs::write(root.join("pnpm-lock.yaml"), lockfile("1.0.1")).unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "change global input and b resolution",
        ],
    );

    let query = format!(
        "query {{ affectedTasks(base: \"{base}\") {{ items {{ fullName reason {{ __typename }} }} \
         }} }}"
    );
    let output = run_turbo(root, &["query", &query]);
    assert!(
        output.status.success(),
        "affected query failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    let queried: HashSet<&str> = items
        .iter()
        .map(|item| item["fullName"].as_str().unwrap())
        .collect();
    assert!(
        queried.contains(&"a#build") && queried.contains(&"b#build"),
        "a is affected by config.txt and b by its changed lockfile resolution: {items:?}"
    );
    let b = items
        .iter()
        .find(|item| item["fullName"] == "b#build")
        .expect("b#build should be affected");
    assert_eq!(
        b["reason"]["__typename"], "TaskPackageDependencyChanged",
        "b excludes config.txt, so its lockfile resolution is the reason: {items:?}"
    );
}

#[test]
fn test_global_input_exclusion_keeps_root_dependency_affectedness() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();
    fs::create_dir_all(root.join("packages/app")).unwrap();
    fs::create_dir_all(root.join("packages/tools")).unwrap();
    fs::write(
        root.join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"pnpm@11.22.0","dependencies":{"tools":"workspace:*"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n",
    )
    .unwrap();
    fs::write(
        root.join("turbo.json"),
        r#"{
  "futureFlags": {
    "globalConfiguration": true,
    "affectedUsingTaskInputs": true,
    "filterUsingTasks": true
  },
  "global": {
    "inputs": ["packages/tools/**"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#,
    )
    .unwrap();
    for name in ["app", "tools"] {
        fs::write(
            root.join("packages").join(name).join("package.json"),
            format!(r#"{{"name":"{name}","version":"1.0.0","scripts":{{"build":"echo {name}"}}}}"#),
        )
        .unwrap();
    }
    fs::write(
        root.join("packages/app/turbo.json"),
        r#"{
  "extends": ["//"],
  "tasks": {
    "build": {
      "inputs": ["$TURBO_DEFAULT$", "!$TURBO_ROOT$/packages/tools/**"]
    }
  }
}"#,
    )
    .unwrap();
    fs::write(root.join("packages/tools/index.js"), "v1\n").unwrap();
    fs::write(
        root.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      tools:\n        \
         specifier: workspace:*\n        version: link:packages/tools\n  packages/app: {}\n  \
         packages/tools: {}\n",
    )
    .unwrap();
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    git(root, &["config", "user.email", "turbo-test@example.com"]);
    git(root, &["config", "user.name", "Turbo Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    let base = head_sha(root);

    fs::write(root.join("packages/tools/index.js"), "v2\n").unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "change a root workspace dependency",
        ],
    );

    let query = format!(
        "query {{ affectedTasks(base: \"{base}\") {{ items {{ fullName reason {{ __typename }} }} \
         }} }}"
    );
    let output = run_turbo(root, &["query", &query]);
    assert!(
        output.status.success(),
        "affected query failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    let queried: HashSet<&str> = items
        .iter()
        .map(|item| item["fullName"].as_str().unwrap())
        .collect();
    assert!(
        queried.contains(&"app#build"),
        "app inherits the root's dependency on tools, so it is affected even though it excludes \
         packages/tools/**: {items:?}"
    );
}

#[test]
fn test_git_range_filter_keeps_global_inputs_without_filter_using_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(
        tempdir.path(),
        r#"{
  "futureFlags": {
    "globalConfiguration": true,
    "affectedUsingTaskInputs": true
  },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#,
    );
    let base = head_sha(tempdir.path());

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change global input", "--quiet"],
    );

    let filtered = dry_run_task_ids(
        tempdir.path(),
        &["build", &format!("--filter=[{base}]"), "--dry=json"],
        &[],
    );
    assert!(
        filtered.contains("app-a#build") && filtered.contains("app-b#build"),
        "Git-range filtering stays package-level, so app-b#build remains affected by config.txt: \
         {filtered:?}"
    );
}

#[test]
fn test_affected_using_task_inputs_alone_applies_exclusions() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(
        tempdir.path(),
        r#"{
  "futureFlags": {
    "globalConfiguration": true,
    "affectedUsingTaskInputs": true
  },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#,
    );
    let base = head_sha(tempdir.path());

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change global input", "--quiet"],
    );

    let affected = dry_run_task_ids(
        tempdir.path(),
        &["build", "--affected", "--dry=json"],
        &[("TURBO_SCM_BASE", &base), ("TURBO_SCM_HEAD", "HEAD")],
    );
    assert_eq!(
        affected,
        HashSet::from(["app-a#build".to_string()]),
        "affectedUsingTaskInputs alone must apply app-b#build's exclusion of config.txt"
    );
}

#[test]
fn test_filter_using_tasks_keeps_package_level_affected_globals() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(
        tempdir.path(),
        r#"{
  "futureFlags": {
    "globalConfiguration": true,
    "filterUsingTasks": true
  },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#,
    );
    let base = head_sha(tempdir.path());

    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change global input", "--quiet"],
    );

    let query = format!("query {{ affectedPackages(base: \"{base}\") {{ items {{ name }} }} }}");
    let output = run_turbo(tempdir.path(), &["query", &query]);
    assert!(
        output.status.success(),
        "affected packages query failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: HashSet<&str> = json["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains("app-a") && names.contains("app-b"),
        "package-level affectedPackages must keep global.inputs for every workspace with \
         filterUsingTasks on: {names:?}"
    );
}
