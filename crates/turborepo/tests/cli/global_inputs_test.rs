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

/// With `globalDependencies`, changing a global dep file invalidates ALL
/// tasks — even tasks that explicitly exclude the file with a negation glob.
/// The negation has no effect because the file is in the global hash, not
/// in per-task inputs.
#[test]
fn test_global_dependencies_cannot_be_excluded_by_task_inputs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_DEPS);

    // First build: both tasks miss
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("FULL TURBO"),
        "expected cache miss on first run, got: {stdout}"
    );

    // Second build: both tasks hit
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {stdout}"
    );

    // Modify the global dep file
    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    // Third build: BOTH tasks miss — app-b's negation glob doesn't help
    // because config.txt is in the global hash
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

/// With `global.inputs` (via `futureFlags.globalConfiguration`), global
/// input files are prepended to every task's inputs instead of being
/// folded into the global hash. This means task-level negation globs
/// can successfully exclude them.
#[test]
fn test_global_inputs_can_be_excluded_and_affect_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS);

    // First build: both tasks miss
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("FULL TURBO"),
        "expected cache miss on first run, got: {stdout}"
    );

    // Second build: both tasks hit
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {stdout}"
    );

    // Record the base commit before changing the global input so the affected
    // assertion below exercises the same transition as the cache assertion.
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

    // Modify the global input file
    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    // Third build: app-a misses (no negation) but app-b HITS (excluded config.txt)
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        !combined.contains("FULL TURBO"),
        "expected at least one cache miss, got: {combined}"
    );
    // app-a has no negation glob → config.txt is in its inputs → cache miss
    assert!(
        combined.contains("app-a:build") && combined.contains("cache miss"),
        "expected app-a cache miss, got: {combined}"
    );
    // app-b excludes config.txt via !$TURBO_ROOT$/config.txt → cache hit
    assert!(
        combined.contains("app-b:build") && combined.contains("cache hit"),
        "expected app-b cache hit (negation glob works with global.inputs), got: {combined}"
    );

    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "change config", "--quiet"],
    );

    // --affected should detect both tasks.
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

/// When `global.inputs` is used and a task has no explicit `inputs` key,
/// the task should still hash all package files (via the default git
/// index behavior) in addition to the global input files.
#[test]
fn test_global_inputs_preserves_default_package_file_hashing() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS);

    // First build: cache miss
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

    // Second build: cache hit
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

    // Modify a package file (not a global input)
    fs::write(
        tempdir.path().join("packages/app-a/index.js"),
        "console.log('modified');",
    )
    .unwrap();

    // Third build: cache miss — package files are still tracked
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

/// When `dependsOn: ["^build"]` creates phantom dependency tasks for
/// packages without a build script (e.g. shared-lib), those phantom tasks
/// must NOT include global inputs in their hash. Otherwise, changing a
/// global input file cascades through the phantom task's hash into
/// downstream tasks that explicitly excluded the file.
#[test]
fn test_global_inputs_exclusion_not_defeated_by_phantom_dependency_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_fixture(tempdir.path(), TURBO_JSON_GLOBAL_INPUTS_TOPO);

    // First build: all miss
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());

    // Second build: all hit
    let output = run_turbo(tempdir.path(), &["build", "--output-logs=hash-only"]);
    assert!(output.status.success());
    let combined = combined_output(&output);
    assert!(
        combined.contains("FULL TURBO"),
        "expected full cache hit on second run, got: {combined}"
    );

    // Modify the global input file
    fs::write(tempdir.path().join("config.txt"), "changed value").unwrap();

    // app-b depends on shared-lib (no build script) via ^build.
    // shared-lib:build is a phantom task — it must NOT hash config.txt.
    // app-b excludes config.txt → should still cache hit.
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

/// A task whose only `inputs` are JIT still has `global.inputs` prepended to
/// its eager globs, so a change to a global input file must invalidate it.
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

/// A task's negation glob on a `global.inputs` file must hold in every
/// path that resolves affectedness against task inputs, not only in hashing:
/// with `globalConfiguration`, `config.txt` is app-b#build's excluded input,
/// so only app-a#build is affected by changing it.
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

/// A task that excludes a `global.inputs` file still gets package-level
/// lockfile affectedness: a range that changes both `config.txt` and one
/// package's resolved dependencies must not let the global input discard the
/// lockfile changes.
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

/// A task that excludes a `global.inputs` file still inherits root package
/// dependencies: discarding the global-input reason must not lose related
/// workspace changes the root package depends on.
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

/// `affectedUsingTaskInputs` alone does not turn a plain Git-range filter into
/// task-input selection, so package-level filtering still treats
/// `global.inputs` as affecting every package's hash.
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

/// `affectedUsingTaskInputs` alone still activates task-input matching for
/// `--affected`, so a task's negation of a global input holds.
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

/// `filterUsingTasks` does not make `affectedPackages` task-input aware, so a
/// global input change still selects every consuming workspace there.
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
