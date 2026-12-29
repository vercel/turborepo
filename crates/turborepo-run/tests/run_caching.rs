#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use turborepo_run::{RemoteCacheStatus, opts::RemoteCacheDisabledReason};
use turborepo_run_summary::{CacheOutcome, CacheSource};
use turborepo_testkit::{RunOutcome, TestRepo, combined_output, workspace_root};

fn monorepo(fixture: &str) -> TestRepo {
    TestRepo::builder()
        .fixture(fixture)
        .package_manager("npm@10.5.0")
        .install_deps(true)
        .build()
        .expect("build test repository")
}

fn fixture_repo(fixture: &str, package_manager: &str) -> TestRepo {
    TestRepo::builder()
        .fixture(fixture)
        .package_manager(package_manager)
        .build()
        .expect("build test repository")
}

fn package_names(outcome: &RunOutcome) -> Vec<String> {
    outcome.packages().iter().map(ToString::to_string).collect()
}

fn task_hash(outcome: &RunOutcome, task_id: &str) -> String {
    outcome
        .task(task_id)
        .unwrap_or_else(|| panic!("task {task_id} is not in the run"))
        .shared
        .hash
        .as_deref()
        .unwrap_or_else(|| panic!("task {task_id} has no hash"))
        .to_owned()
}

fn cache_status(outcome: &RunOutcome, task_id: &str) -> CacheOutcome {
    outcome
        .task(task_id)
        .unwrap_or_else(|| panic!("task {task_id} is not in the run"))
        .shared
        .cache
        .status()
}

fn task_input_hash(outcome: &RunOutcome, task_id: &str, input: &str) -> String {
    outcome
        .task(task_id)
        .unwrap_or_else(|| panic!("task {task_id} is not in the run"))
        .shared
        .inputs
        .iter()
        .find(|(path, _)| path.as_str() == input)
        .unwrap_or_else(|| panic!("task {task_id} has no input {input}"))
        .1
        .clone()
}

fn head_sha(repo: &TestRepo) -> String {
    String::from_utf8(repo.git(&["rev-parse", "HEAD"]).unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn test_basic_monorepo_cache_behaviors() {
    let repo = monorepo("basic_monorepo");
    let args = ["run", "build", "--output-logs=none", "--filter=my-app"];

    let first = repo.run_with_env(&args, &[("SOME_ENV_VAR", "hi")]).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!((first.cached(), first.attempted()), (0, 1));

    let second = repo.run_with_env(&args, &[("SOME_ENV_VAR", "hi")]).unwrap();
    assert_eq!((second.cached(), second.attempted()), (1, 1));
    assert!(second.full_turbo());

    let third = repo.run(&args).unwrap();
    assert_eq!((third.cached(), third.attempted()), (0, 1));

    repo.run(&["run", "build", "--output-logs=none"]).unwrap();

    let dry = repo.run(&["run", "build", "--dry=json"]).unwrap();
    let my_app_task = dry.task("my-app#build").expect("my-app#build is planned");
    let hash = task_hash(&dry, "my-app#build");

    let meta_path = repo.root().join(format!(".turbo/cache/{hash}-meta.json"));
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    let duration = meta["duration"].as_u64().unwrap();
    assert!(duration > 0, "cache duration should be > 0, got {duration}");

    let cache = &my_app_task.shared.cache;
    assert!(cache.local);
    assert!(!cache.remote);
    assert_eq!(cache.status(), CacheOutcome::Hit);
    assert_eq!(cache.source(), Some(CacheSource::Local));

    let remote_requested = repo
        .run_with_env(
            &["run", "build", "--output-logs=none"],
            &[("TURBO_CACHE", "remote:rw")],
        )
        .unwrap();
    assert!(matches!(
        remote_requested.remote_cache_status(),
        RemoteCacheStatus::Disabled(RemoteCacheDisabledReason::RequestedWithoutCredentials)
    ));
}

#[test]
fn test_root_deps_caching() {
    let repo = monorepo("root_deps");

    let empty = repo
        .run(&["build", "--filter=[HEAD]", "--dry=json"])
        .unwrap();
    assert_eq!(package_names(&empty), Vec::<String>::new());

    let miss = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&miss, "another#build"), CacheOutcome::Miss);
    let initial_hash = task_hash(&miss, "another#build");
    insta::assert_snapshot!("root_deps_initial_hash", initial_hash);

    let hit = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&hit, "another#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&hit, "another#build"), initial_hash);
    assert!(hit.full_turbo());

    fs::write(repo.root().join("packages/util/important.txt"), "").unwrap();
    let changed = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&changed, "another#build"), CacheOutcome::Miss);
    let new_hash = task_hash(&changed, "another#build");
    assert_ne!(
        initial_hash, new_hash,
        "hash should change after root dep change"
    );
    insta::assert_snapshot!("root_deps_changed_hash", new_hash);

    let all = repo
        .run(&["build", "--filter=[HEAD]", "--dry=json"])
        .unwrap();
    assert_eq!(
        package_names(&all),
        ["//", "another", "my-app", "util", "yet-another"]
    );

    fs::create_dir_all(repo.root().join("packages/util/dist")).unwrap();
    fs::write(repo.root().join("packages/util/dist/unused.txt"), "").unwrap();
    let ignored = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&ignored, "another#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&ignored, "another#build"), new_hash);

    let dependants = repo
        .run(&["build", "--filter=...util", "--dry=json"])
        .unwrap();
    assert_eq!(
        package_names(&dependants),
        ["//", "another", "my-app", "util", "yet-another"]
    );

    let dependencies = repo
        .run(&["build", "--filter=another...", "--dry=json"])
        .unwrap();
    assert_eq!(
        package_names(&dependencies),
        ["another", "util", "yet-another"]
    );
}

#[test]
fn test_excluded_inputs() {
    let repo = monorepo("basic_monorepo");

    let src = workspace_root()
        .unwrap()
        .join("turborepo-tests/integration/fixtures/run_caching/excluded_inputs/turbo.json");
    fs::copy(&src, repo.root().join("turbo.json")).unwrap();
    repo.git(&[
        "commit",
        "-am",
        "Update turbo.json to include special inputs config",
        "--quiet",
    ])
    .unwrap();

    let miss = repo.run(&["run", "build", "--filter=my-app"]).unwrap();
    assert_eq!(cache_status(&miss, "my-app#build"), CacheOutcome::Miss);
    let hash = task_hash(&miss, "my-app#build");
    insta::assert_snapshot!("excluded_inputs_hash", hash);
    assert_eq!((miss.cached(), miss.attempted()), (0, 1));

    fs::write(
        repo.root().join("apps/my-app/excluded.txt"),
        "new excluded value\n",
    )
    .unwrap();

    let hit = repo.run(&["run", "build", "--filter=my-app"]).unwrap();
    assert_eq!(cache_status(&hit, "my-app#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&hit, "my-app#build"), hash);
    assert_eq!((hit.cached(), hit.attempted()), (1, 1));
    assert!(hit.full_turbo());
}

#[test]
fn test_tracked_outputs_invalidate_cache_and_preserve_committed_edits() {
    let repo = monorepo("basic_monorepo");
    let app = repo.root().join("apps/my-app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(app.join("dist")).unwrap();
    fs::write(app.join("src/input.txt"), "source\n").unwrap();
    fs::write(app.join("dist/LICENSE"), "license v1\n").unwrap();
    fs::write(
        app.join("package.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "my-app",
            "scripts": {
                "build": "node -e \"const fs = require('fs'); fs.mkdirSync('dist', { recursive: true }); fs.copyFileSync('src/input.txt', 'dist/out.txt')\""
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        repo.root().join("turbo.json"),
        r#"{"tasks":{"build":{"inputs":["src/**"],"outputs":["dist/**"]}}}"#,
    )
    .unwrap();
    repo.git(&["add", "."]).unwrap();
    repo.git(&["commit", "-qm", "add tracked output"]).unwrap();

    let args = ["run", "build", "--filter=my-app", "--output-logs=hash-only"];
    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    let first_hash = task_hash(&first, "my-app#build");

    fs::write(app.join("dist/LICENSE"), "license v2\n").unwrap();
    repo.git(&["add", "apps/my-app/dist/LICENSE"]).unwrap();
    repo.git(&["commit", "-qm", "update license"]).unwrap();
    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    let second_hash = task_hash(&second, "my-app#build");
    assert_ne!(first_hash, second_hash);
    assert_eq!(
        fs::read_to_string(app.join("dist/LICENSE")).unwrap(),
        "license v2\n"
    );

    fs::remove_file(app.join("dist/out.txt")).unwrap();
    let third = repo.run(&args).unwrap();
    assert_eq!(third.exit_code(), 0);
    assert_eq!(cache_status(&third, "my-app#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&third, "my-app#build"), second_hash);
    assert_eq!(
        fs::read_to_string(app.join("dist/out.txt")).unwrap(),
        "source\n"
    );
    assert_eq!(
        fs::read_to_string(app.join("dist/LICENSE")).unwrap(),
        "license v2\n"
    );
    repo.git(&["diff", "--exit-code"]).unwrap();
}

#[test]
fn test_dependency_outputs_hashes_materialized_dependency_outputs() {
    let repo = monorepo("basic_monorepo");

    fs::write(repo.root().join("apps/my-app/seed.txt"), "v1\n").unwrap();
    fs::create_dir_all(repo.root().join("apps/my-app/src/generated")).unwrap();
    fs::write(
        repo.root().join("apps/my-app/src/generated/schema.txt"),
        "v1\n",
    )
    .unwrap();
    fs::write(
        repo.root().join("apps/my-app/package.json"),
        r#"{
  "name": "my-app",
  "scripts": {
    "codegen": "node -e \"const fs = require('fs'); fs.mkdirSync('src/generated', { recursive: true }); fs.writeFileSync('src/generated/schema.txt', fs.readFileSync('seed.txt'))\"",
    "build": "node -e \"const fs = require('fs'); fs.mkdirSync('.output', { recursive: true }); fs.writeFileSync('.output/result.txt', fs.readFileSync('src/generated/schema.txt'))\""
  },
  "dependencies": {
    "util": "*"
  }
}
"#,
    )
    .unwrap();
    fs::write(
        repo.root().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "codegen": {
      "cache": false,
      "inputs": ["$TURBO_DEFAULT$", "!seed.txt", "!src/generated/**", "!.output/**"],
      "outputs": ["src/generated/**"]
    },
    "build": {
      "dependsOn": ["codegen"],
      "inputs": [
        {
          "mode": "startup",
          "withDefaults": true,
          "globs": ["!seed.txt", "!src/generated/**", "!.output/**"]
        },
        {
          "mode": "dependencyOutputs",
          "from": ["codegen"]
        }
      ],
      "outputs": [".output/**"]
    }
  }
}
"#,
    )
    .unwrap();
    repo.git(&["add", "."]).unwrap();
    repo.git(&["commit", "-m", "commit generated output", "--quiet"])
        .unwrap();

    let args = ["run", "build", "--filter=my-app", "--output-logs=none"];
    let first = repo.run(&args).unwrap();
    assert_eq!((first.cached(), first.attempted()), (0, 2));

    let second = repo.run(&args).unwrap();
    assert_eq!((second.cached(), second.attempted()), (1, 2));

    fs::write(repo.root().join("apps/my-app/seed.txt"), "v2\n").unwrap();
    let third = repo.run(&args).unwrap();
    assert_eq!((third.cached(), third.attempted()), (0, 2));
    assert_eq!(
        fs::read_to_string(repo.root().join("apps/my-app/.output/result.txt")).unwrap(),
        "v2\n"
    );
}

#[test]
fn test_gitignored_output_deletion_restores_from_cache() {
    let repo = monorepo("basic_monorepo");

    fs::write(
        repo.root().join("apps/my-app/package.json"),
        r#"{
  "name": "my-app",
  "scripts": {
    "build": "node -e \"require('fs').mkdirSync('.output', { recursive: true }); require('fs').writeFileSync('.output/result.txt', 'built\\n')\"",
    "maybefails": "exit 4"
  },
  "dependencies": {
    "util": "*"
  }
}
"#,
    )
    .unwrap();

    fs::write(
        repo.root().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "outputs": [".output/**"]
    }
  }
}
"#,
    )
    .unwrap();

    fs::write(repo.root().join("apps/my-app/.gitignore"), ".output\n").unwrap();

    repo.git(&["add", "."]).unwrap();
    repo.git(&[
        "commit",
        "-m",
        "configure gitignored build output",
        "--quiet",
    ])
    .unwrap();

    let args = ["run", "build", "--filter=my-app", "--output-logs=hash-only"];
    let first = repo.run(&args).unwrap();
    assert_eq!(cache_status(&first, "my-app#build"), CacheOutcome::Miss);

    let second = repo.run(&args).unwrap();
    assert!(second.full_turbo());

    let output_dir = repo.root().join("apps/my-app/.output");
    fs::remove_dir_all(&output_dir).unwrap();

    let third = repo.run(&args).unwrap();
    assert!(
        third.full_turbo(),
        "expected deleted gitignored output to restore from cache"
    );
    assert!(
        output_dir.join("result.txt").exists(),
        "expected cache hit to restore deleted output"
    );
}

#[test]
fn test_global_deps_change_causes_cache_miss() {
    let repo = fixture_repo("global_deps", "npm@10.5.0");
    let args = ["build", "-F", "my-app", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "my-app#build"), CacheOutcome::Miss);

    fs::write(repo.root().join("global_deps/foo.txt"), "new text").unwrap();

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "my-app#build"), CacheOutcome::Miss);

    let contributing = repo.root().join("global_deps/CONTRIBUTING.md");
    let mut contents = fs::read_to_string(&contributing).unwrap_or_default();
    contents.push_str("\nSubmit a PR!");
    fs::write(&contributing, contents).unwrap();

    let third = repo.run(&args).unwrap();
    assert_eq!(third.exit_code(), 0);
    assert_eq!(cache_status(&third, "my-app#build"), CacheOutcome::Hit);
    assert!(third.full_turbo());
}

#[test]
fn test_baseline_cache_hit() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    let args = ["run", "build", "--filter=util", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "util#build"), CacheOutcome::Miss);

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "util#build"), CacheOutcome::Hit);
    assert!(second.full_turbo());
}

#[test]
fn test_input_directory_glob_causes_cache_miss() {
    let repo = fixture_repo("dir_globs", "npm@10.5.0");
    let args = ["build", "--filter=util", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "util#build"), CacheOutcome::Miss);

    fs::write(repo.root().join("packages/util/src/oops.txt"), "").unwrap();

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "util#build"), CacheOutcome::Miss);

    let hello = fs::read_to_string(repo.root().join("packages/util/dist/hello.txt")).unwrap();
    assert!(hello.contains("world"));

    fs::remove_file(repo.root().join("packages/util/dist/hello.txt")).unwrap();

    let third = repo.run(&args).unwrap();
    assert_eq!(third.exit_code(), 0);
    assert_eq!(cache_status(&third, "util#build"), CacheOutcome::Hit);
    assert!(third.full_turbo());

    let hello_restored =
        fs::read_to_string(repo.root().join("packages/util/dist/hello.txt")).unwrap();
    assert!(hello_restored.contains("world"));
}

#[test]
fn test_gitignored_file_in_explicit_inputs() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    let src = workspace_root()
        .unwrap()
        .join("turborepo-tests/integration/fixtures/turbo-configs/gitignored-inputs.json");
    fs::copy(&src, repo.root().join("turbo.json")).unwrap();
    repo.commit_all("replace turbo.json").unwrap();

    repo.write_file("packages/util/internal.txt", "hello world\n")
        .unwrap();
    let mut gitignore = fs::read_to_string(repo.root().join(".gitignore")).unwrap_or_default();
    gitignore.push_str("\npackages/util/internal.txt\n");
    repo.write_file(".gitignore", gitignore).unwrap();
    repo.git(&["add", "."]).unwrap();
    repo.git(&["commit", "-m", "add internal.txt", "--quiet"])
        .unwrap();

    let args = [
        "run",
        "build",
        "--filter=util",
        "--output-logs=hash-only",
        "--summarize",
    ];
    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "util#build"), CacheOutcome::Miss);
    let first_hash = task_input_hash(&first, "util#build", "internal.txt");

    repo.write_file("packages/util/internal.txt", "hello world\nchanged!\n")
        .unwrap();

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "util#build"), CacheOutcome::Miss);
    let second_hash = task_input_hash(&second, "util#build", "internal.txt");
    assert_ne!(
        first_hash, second_hash,
        "internal.txt hash should change after content change"
    );
}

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

fn global_inputs_repo(turbo_json: &str) -> TestRepo {
    let repo = fixture_repo("global_inputs", "npm@10.5.0");
    repo.write_file("turbo.json", turbo_json).unwrap();
    repo.commit_all("set turbo config").unwrap();
    repo
}

#[test]
fn test_global_dependencies_cannot_be_excluded_by_task_inputs() {
    let repo = global_inputs_repo(TURBO_JSON_GLOBAL_DEPS);
    let args = ["build", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert!(!first.full_turbo());

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert!(second.full_turbo());

    repo.write_file("config.txt", "changed value").unwrap();

    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert_eq!(cache_status(&changed, "app-a#build"), CacheOutcome::Miss);
    assert_eq!(cache_status(&changed, "app-b#build"), CacheOutcome::Miss);
}

#[test]
fn test_global_inputs_can_be_excluded_and_affect_tasks() {
    let repo = global_inputs_repo(TURBO_JSON_GLOBAL_INPUTS);
    let args = ["build", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert!(!first.full_turbo());

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert!(second.full_turbo());

    let base_sha = head_sha(&repo);
    repo.write_file("config.txt", "changed value").unwrap();

    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert!(!changed.full_turbo());
    assert_eq!(cache_status(&changed, "app-a#build"), CacheOutcome::Miss);
    assert_eq!(cache_status(&changed, "app-b#build"), CacheOutcome::Hit);

    repo.commit_all("change config").unwrap();

    let affected = repo
        .run_with_env(
            &["build", "--affected", "--output-logs=hash-only"],
            &[("TURBO_SCM_BASE", &base_sha), ("TURBO_SCM_HEAD", "HEAD")],
        )
        .unwrap();
    assert_eq!(affected.exit_code(), 0);
    assert!(affected.task("app-a#build").is_some());
    assert!(affected.task("app-b#build").is_some());
}

#[test]
fn test_global_inputs_preserves_default_package_file_hashing() {
    let repo = global_inputs_repo(TURBO_JSON_GLOBAL_INPUTS);
    let args = ["build", "-F", "app-a", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "app-a#build"), CacheOutcome::Miss);

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "app-a#build"), CacheOutcome::Hit);
    assert!(second.full_turbo());

    repo.write_file("packages/app-a/index.js", "console.log('modified');")
        .unwrap();

    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert_eq!(cache_status(&changed, "app-a#build"), CacheOutcome::Miss);
}

#[test]
fn test_global_inputs_exclusion_not_defeated_by_phantom_dependency_tasks() {
    let repo = global_inputs_repo(TURBO_JSON_GLOBAL_INPUTS_TOPO);
    let args = ["build", "--output-logs=hash-only"];

    repo.run(&args).unwrap();
    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert!(second.full_turbo());

    repo.write_file("config.txt", "changed value").unwrap();

    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert_eq!(cache_status(&changed, "app-a#build"), CacheOutcome::Miss);
    assert_eq!(cache_status(&changed, "app-b#build"), CacheOutcome::Hit);
}

#[test]
fn test_global_inputs_invalidate_jit_only_task() {
    let repo = global_inputs_repo(TURBO_JSON_GLOBAL_INPUTS_JIT);
    let args = ["build", "-F", "app-a", "--output-logs=hash-only"];

    let first = repo.run(&args).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!(cache_status(&first, "app-a#build"), CacheOutcome::Miss);

    let second = repo.run(&args).unwrap();
    assert_eq!(second.exit_code(), 0);
    assert_eq!(cache_status(&second, "app-a#build"), CacheOutcome::Hit);

    repo.write_file("config.txt", "changed value").unwrap();

    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert_eq!(cache_status(&changed, "app-a#build"), CacheOutcome::Miss);
}

fn write_bun_patch_files(repo: &TestRepo, mark: &str) {
    repo.write_file(
        "patches/dep-a.patch",
        format!(
            "diff --git a/index.js b/index.js\n--- a/index.js\n+++ b/index.js\n@@ -1 +1 \
             @@\n-module.exports = 'original';\n+module.exports = '{mark}';\n"
        ),
    )
    .unwrap();
    repo.write_file(
        "node_modules/dep-a/index.js",
        format!("module.exports = '{mark}';\n"),
    )
    .unwrap();
}

fn bun_patch_repo() -> TestRepo {
    let mut builder = TestRepo::builder()
        .file(
            "package.json",
            r#"{"name":"root","private":true,"packageManager":"bun@1.4.2","workspaces":["packages/*"],"patchedDependencies":{"dep-a@1.1.0":"patches/dep-a.patch"}}"#,
        )
        .file(
            "bun.lock",
            r#"{
              "lockfileVersion": 1,
              "workspaces": {
                "": {"name":"root"},
                "packages/a": {"name":"a","dependencies":{"dep-a":"1.1.0"}},
                "packages/b": {"name":"b"}
              },
              "packages": {
                "a": ["a@workspace:packages/a"],
                "b": ["b@workspace:packages/b"],
                "dep-a": ["dep-a@1.1.0", "", {}, "sha512-dep-a"]
              },
              "patchedDependencies": {"dep-a@1.1.0":"patches/dep-a.patch"}
            }"#,
        )
        .file(
            "turbo.json",
            r#"{"tasks":{"build":{"outputs":["dist/**"]}}}"#,
        )
        .file(".gitignore", "node_modules\n.turbo\ndist\n");
    for (name, value) in [("a", "require('dep-a')"), ("b", "'unrelated'")] {
        let dependencies = if name == "a" {
            serde_json::json!({"dep-a": "1.1.0"})
        } else {
            serde_json::json!({})
        };
        builder = builder
            .file(
                format!("packages/{name}/package.json"),
                serde_json::json!({
                    "name": name,
                    "dependencies": dependencies,
                    "scripts": {"build": "node build.cjs"}
                })
                .to_string(),
            )
            .file(
                format!("packages/{name}/build.cjs"),
                format!(
                    "const fs = require('fs'); fs.mkdirSync('dist', {{recursive: true}}); \
                     fs.writeFileSync('dist/out.json', JSON.stringify({value}));"
                ),
            );
    }
    let repo = builder.build().unwrap();
    write_bun_patch_files(&repo, "P1");
    repo
}

#[test]
fn bun_patch_content_changes_invalidate_only_consumers() {
    let repo = bun_patch_repo();
    let args = ["run", "build", "--output-logs=hash-only"];

    let initial = repo.run(&args).unwrap();
    assert_eq!(initial.exit_code(), 0);
    assert_eq!((initial.cached(), initial.attempted()), (0, 2));
    assert_eq!(
        fs::read_to_string(repo.root().join("packages/a/dist/out.json")).unwrap(),
        "\"P1\""
    );
    let warm = repo.run(&args).unwrap();
    assert_eq!(warm.exit_code(), 0);
    assert_eq!((warm.cached(), warm.attempted()), (2, 2));
    assert!(warm.full_turbo());
    let lockfile_before = fs::read(repo.root().join("bun.lock")).unwrap();
    let manifest_before = fs::read(repo.root().join("package.json")).unwrap();

    write_bun_patch_files(&repo, "P2");
    let changed = repo.run(&args).unwrap();
    assert_eq!(changed.exit_code(), 0);
    assert_eq!(cache_status(&changed, "a#build"), CacheOutcome::Miss);
    assert_eq!(cache_status(&changed, "b#build"), CacheOutcome::Hit);
    assert_eq!((changed.cached(), changed.attempted()), (1, 2));
    assert_eq!(
        fs::read_to_string(repo.root().join("packages/a/dist/out.json")).unwrap(),
        "\"P2\""
    );
    assert_eq!(
        fs::read(repo.root().join("bun.lock")).unwrap(),
        lockfile_before
    );
    assert_eq!(
        fs::read(repo.root().join("package.json")).unwrap(),
        manifest_before
    );

    let warm = repo.run(&args).unwrap();
    assert_eq!(warm.exit_code(), 0);
    assert_eq!((warm.cached(), warm.attempted()), (2, 2));
    assert!(warm.full_turbo());

    fs::remove_file(repo.root().join("patches/dep-a.patch")).unwrap();
    let output = repo
        .turbo()
        .unwrap()
        .args(["run", "build", "--output-logs=hash-only"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(combined_output(&output).contains("patches/dep-a.patch"));
}

#[test]
fn test_filter_git_range_no_changes() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");

    let outcome = repo.run(&["run", "build", "--filter=[main]"]).unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.attempted(), 0);
    assert_eq!(outcome.success(), 0);
    assert!(outcome.tasks().is_empty());
}

#[test]
fn test_filter_git_range_with_unstaged() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    repo.write_file("bar.txt", "new file contents\n").unwrap();

    let outcome = repo.run(&["run", "build", "--filter=[main]"]).unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(package_names(&outcome), ["//"]);
}

#[test]
fn test_filter_git_range_committed_change() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    let foo_path = repo.root().join("foo.txt");
    let mut contents = fs::read_to_string(&foo_path).unwrap_or_default();
    contents.push_str("\nglobal dependency");
    fs::write(&foo_path, contents).unwrap();
    repo.git(&["commit", "-am", "global dependency change", "--quiet"])
        .unwrap();

    let outcome = repo
        .run(&["run", "build", "--filter=[HEAD^]", "--output-logs", "none"])
        .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!((outcome.success(), outcome.attempted()), (2, 2));
}

#[test]
fn test_filter_git_range_two_dot_committed_change() {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    let foo_path = repo.root().join("foo.txt");
    let mut contents = fs::read_to_string(&foo_path).unwrap_or_default();
    contents.push_str("\nglobal dependency");
    fs::write(&foo_path, contents).unwrap();
    repo.git(&["commit", "-am", "global dependency change", "--quiet"])
        .unwrap();

    let outcome = repo
        .run(&[
            "run",
            "build",
            "--filter=[HEAD^..HEAD]",
            "--output-logs",
            "none",
        ])
        .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!((outcome.success(), outcome.attempted()), (2, 2));
}

fn affected_branch_repo() -> TestRepo {
    let repo = fixture_repo("basic_monorepo", "npm@10.5.0");
    repo.git(&["checkout", "-b", "my-branch"]).unwrap();
    repo
}

#[test]
fn test_affected_run_with_file_change() {
    let repo = affected_branch_repo();
    repo.write_file("apps/my-app/new.js", "foo").unwrap();

    let outcome = repo
        .run(&["run", "build", "--affected", "--log-order", "grouped"])
        .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(package_names(&outcome), ["my-app"]);
    assert_eq!((outcome.success(), outcome.attempted()), (1, 1));
}

#[test]
fn test_affected_scm_base_override() {
    let repo = affected_branch_repo();
    repo.write_file("apps/my-app/new.js", "foo").unwrap();
    repo.git(&["add", "."]).unwrap();
    repo.git(&["commit", "-m", "add foo", "--quiet"]).unwrap();

    let outcome = repo
        .run_with_env(
            &["run", "build", "--affected", "--log-order", "grouped"],
            &[("TURBO_SCM_BASE", "HEAD")],
        )
        .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!((outcome.success(), outcome.attempted()), (0, 0));
}

#[test]
fn test_affected_scm_head_override() {
    let repo = affected_branch_repo();
    repo.write_file("apps/my-app/new.js", "foo").unwrap();
    repo.git(&["add", "."]).unwrap();
    repo.git(&["commit", "-m", "add foo", "--quiet"]).unwrap();

    let outcome = repo
        .run_with_env(
            &["run", "build", "--affected", "--log-order", "grouped"],
            &[("TURBO_SCM_HEAD", "main")],
        )
        .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!((outcome.success(), outcome.attempted()), (0, 0));
}
