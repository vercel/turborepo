#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use turborepo_run::{RemoteCacheStatus, opts::RemoteCacheDisabledReason};
use turborepo_run_summary::{CacheOutcome, CacheSource};
use turborepo_testkit::{RunOutcome, TestRepo, workspace_root};

fn monorepo(fixture: &str) -> TestRepo {
    TestRepo::builder()
        .fixture(fixture)
        .package_manager("npm@10.5.0")
        .install_deps(true)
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

#[test]
fn test_basic_monorepo_cache_behaviors() {
    let repo = monorepo("basic_monorepo");
    let args = ["run", "build", "--output-logs=none", "--filter=my-app"];

    // Run 1: with env var -> cache miss
    let first = repo.run_with_env(&args, &[("SOME_ENV_VAR", "hi")]).unwrap();
    assert_eq!(first.exit_code(), 0);
    assert_eq!((first.cached(), first.attempted()), (0, 1));

    // Run 2: same env var -> cache hit
    let second = repo.run_with_env(&args, &[("SOME_ENV_VAR", "hi")]).unwrap();
    assert_eq!((second.cached(), second.attempted()), (1, 1));
    assert!(second.full_turbo());

    // Run 3: without env var -> cache miss
    let third = repo.run(&args).unwrap();
    assert_eq!((third.cached(), third.attempted()), (0, 1));

    // Warm cache
    repo.run(&["run", "build", "--output-logs=none"]).unwrap();

    // Dry run to get cache state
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

    // No packages in scope at HEAD
    let empty = repo
        .run(&["build", "--filter=[HEAD]", "--dry=json"])
        .unwrap();
    assert_eq!(package_names(&empty), Vec::<String>::new());

    // Warm cache: cache miss -> snapshot the hash
    let miss = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&miss, "another#build"), CacheOutcome::Miss);
    let initial_hash = task_hash(&miss, "another#build");
    insta::assert_snapshot!("root_deps_initial_hash", initial_hash);

    // Cache hit -> same hash
    let hit = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&hit, "another#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&hit, "another#build"), initial_hash);
    assert!(hit.full_turbo());

    // Touch a root internal dependency -> cache miss with a different hash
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

    // All packages in scope after root dep change
    let all = repo
        .run(&["build", "--filter=[HEAD]", "--dry=json"])
        .unwrap();
    assert_eq!(
        package_names(&all),
        ["//", "another", "my-app", "util", "yet-another"]
    );

    // Touch a gitignored file -> still a cache hit with the same hash
    fs::create_dir_all(repo.root().join("packages/util/dist")).unwrap();
    fs::write(repo.root().join("packages/util/dist/unused.txt"), "").unwrap();
    let ignored = repo
        .run(&["build", "--filter=another", "--output-logs=hash-only"])
        .unwrap();
    assert_eq!(cache_status(&ignored, "another#build"), CacheOutcome::Hit);
    assert_eq!(task_hash(&ignored, "another#build"), new_hash);

    // Dependants of root dep
    let dependants = repo
        .run(&["build", "--filter=...util", "--dry=json"])
        .unwrap();
    assert_eq!(
        package_names(&dependants),
        ["//", "another", "my-app", "util", "yet-another"]
    );

    // Dependencies of another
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

    // Run 1: cache miss -> capture the hash
    let miss = repo.run(&["run", "build", "--filter=my-app"]).unwrap();
    assert_eq!(cache_status(&miss, "my-app#build"), CacheOutcome::Miss);
    let hash = task_hash(&miss, "my-app#build");
    insta::assert_snapshot!("excluded_inputs_hash", hash);
    assert_eq!((miss.cached(), miss.attempted()), (0, 1));

    // Modify the excluded file
    fs::write(
        repo.root().join("apps/my-app/excluded.txt"),
        "new excluded value\n",
    )
    .unwrap();

    // Run 2: still a cache hit with the same hash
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
