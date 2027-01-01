#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashSet, fs};

use turborepo_run_summary::CacheOutcome;
use turborepo_testkit::{GitSetup, RunOutcome, TestRepo};

fn entrypoint_repo(strict_entrypoints: bool, filter_using_tasks: bool) -> TestRepo {
    let repo = TestRepo::builder()
        .fixture("basic_monorepo")
        .package_manager("npm@10.5.0")
        .build()
        .expect("build entrypoint test repository");

    let app_path = repo.root().join("apps/my-app/package.json");
    let mut app: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&app_path).unwrap()).unwrap();
    app["scripts"]["test"] = "echo testing".into();
    app["scripts"]["test-transit"] = "echo testing transit".into();
    fs::write(&app_path, serde_json::to_string_pretty(&app).unwrap()).unwrap();

    let another_path = repo.root().join("packages/another/package.json");
    let mut another: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&another_path).unwrap()).unwrap();
    another["scripts"]["build"] = "echo building".into();
    another["scripts"]["package:types"] = "echo checking package".into();
    fs::write(
        &another_path,
        serde_json::to_string_pretty(&another).unwrap(),
    )
    .unwrap();

    let turbo_json = serde_json::json!({
        "futureFlags": {
            "strictTaskEntrypointSelection": strict_entrypoints,
            "filterUsingTasks": filter_using_tasks
        },
        "tasks": {
            "build": { "dependsOn": ["^build"] },
            "test": { "dependsOn": ["build"] },
            "checks": { "dependsOn": ["build"] },
            "package-checks": { "dependsOn": ["package:types"] },
            "package:types": {},
            "transit": { "dependsOn": ["^transit"] },
            "topo": { "dependsOn": ["^topo"] },
            "test-transit": { "dependsOn": ["transit"] }
        }
    });
    repo.write_file(
        "turbo.json",
        serde_json::to_string_pretty(&turbo_json).unwrap(),
    )
    .unwrap();
    repo.commit_all("entrypoint fixture").unwrap();
    repo
}

fn command_repo(turbo_json: &str) -> TestRepo {
    let repo = TestRepo::builder()
        .fixture("basic_monorepo")
        .package_manager("npm@10.5.0")
        .build()
        .expect("build command test repository");
    repo.write_file("turbo.json", turbo_json).unwrap();
    repo.commit_all("turbo.json").unwrap();
    repo
}

fn dry_tasks(repo: &TestRepo, args: &[&str]) -> HashSet<String> {
    let mut command = vec!["run"];
    command.extend_from_slice(args);
    command.push("--dry=json");
    let outcome = repo.run(&command).expect("dry run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    outcome
        .tasks()
        .iter()
        .map(|task| task.task_id.to_string())
        .collect()
}

fn task_command<'a>(outcome: &'a RunOutcome, task_id: &str) -> &'a str {
    &outcome
        .task(task_id)
        .unwrap_or_else(|| panic!("{task_id} missing from run outcome"))
        .shared
        .command
}

fn task_hash(outcome: &RunOutcome, task_id: &str) -> String {
    outcome
        .task(task_id)
        .unwrap_or_else(|| panic!("{task_id} missing from run outcome"))
        .shared
        .hash
        .as_deref()
        .unwrap_or_else(|| panic!("{task_id} has no hash"))
        .to_owned()
}

#[test]
fn strict_entrypoints_without_task_filter() {
    let repo = entrypoint_repo(true, false);

    assert_eq!(
        dry_tasks(&repo, &["test"]),
        HashSet::from([
            "my-app#test".to_string(),
            "my-app#build".to_string(),
            "util#build".to_string(),
        ]),
        "requested task starts only where it has a command"
    );

    let checks = dry_tasks(&repo, &["checks"]);
    for expected in [
        "my-app#checks",
        "util#checks",
        "another#checks",
        "my-app#build",
        "util#build",
        "another#build",
    ] {
        assert!(
            checks.contains(expected),
            "task without commands remains an orchestration task: missing {expected} in {checks:?}"
        );
    }

    assert_eq!(
        dry_tasks(&repo, &["package-checks"]),
        HashSet::from([
            "another#package-checks".to_string(),
            "another#package:types".to_string(),
        ]),
        "orchestration task prunes branches without runnable work"
    );

    let topo = dry_tasks(&repo, &["topo"]);
    for expected in ["my-app#topo", "util#topo", "another#topo"] {
        assert!(
            topo.contains(expected),
            "fully scriptless orchestration graph is preserved: missing {expected} in {topo:?}"
        );
    }

    let build_and_test = dry_tasks(&repo, &["build", "test"]);
    assert!(build_and_test.contains("another#build"));
    assert!(!build_and_test.contains("another#test"));
    assert!(!build_and_test.contains("util#test"));

    let test_transit = dry_tasks(&repo, &["test-transit"]);
    assert!(test_transit.contains("my-app#transit"));
    assert!(test_transit.contains("util#transit"));

    assert!(
        dry_tasks(&repo, &["test", "--filter=another"]).is_empty(),
        "package filter skips a missing command and its dependencies"
    );
}

#[test]
fn strict_entrypoints_with_task_filter() {
    let repo = entrypoint_repo(true, true);

    assert_eq!(
        dry_tasks(&repo, &["package-checks", "--filter=another"]),
        HashSet::from([
            "another#package-checks".to_string(),
            "another#package:types".to_string(),
        ]),
        "task filter selects orchestration branch with runnable work"
    );
    assert!(
        dry_tasks(&repo, &["package-checks", "--filter=my-app"]).is_empty(),
        "task filter skips orchestration branch without runnable work"
    );

    assert!(
        dry_tasks(&repo, &["test", "--filter=another"]).is_empty(),
        "task filter skips a missing command without dependency expansion"
    );

    assert_eq!(
        dry_tasks(&repo, &["test", "--filter=another..."]),
        HashSet::from(["another#build".to_string()]),
        "task filter explicitly selects dependencies through a missing command"
    );
}

#[test]
fn non_strict_entrypoints_preserve_missing_branches() {
    let package_scoped = entrypoint_repo(false, false);
    let tasks = dry_tasks(&package_scoped, &["test"]);
    assert!(tasks.contains("another#test"));
    assert!(tasks.contains("another#build"));
    assert!(tasks.contains("util#test"));

    let task_filtered = entrypoint_repo(false, true);
    let tasks = dry_tasks(&task_filtered, &["test", "--filter=another"]);
    assert!(tasks.contains("another#test"));
    assert!(tasks.contains("another#build"));
}

#[test]
fn root_task_entrypoints_follow_strict_selection_and_command_overrides() {
    let repo = TestRepo::builder()
        .fixture("basic_monorepo")
        .package_manager("npm@10.5.0")
        .build()
        .expect("build root entrypoint test repository");

    let root_pkg_path = repo.root().join("package.json");
    let mut root_pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&root_pkg_path).unwrap()).unwrap();
    root_pkg["scripts"]["root-build"] = "echo root-script".into();
    root_pkg["scripts"]["root-optout"] =
        "node -e \"require('fs').writeFileSync('root-optout.txt', 'ran')\"".into();
    fs::write(
        &root_pkg_path,
        serde_json::to_string_pretty(&root_pkg).unwrap(),
    )
    .unwrap();

    let app_path = repo.root().join("apps/my-app/package.json");
    let mut app: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&app_path).unwrap()).unwrap();
    app["scripts"]["test"] = "echo testing".into();
    fs::write(&app_path, serde_json::to_string_pretty(&app).unwrap()).unwrap();

    let write_turbo_json = |filter_using_tasks: bool| {
        let turbo_json = serde_json::json!({
            "futureFlags": {
                "strictTaskEntrypointSelection": true,
                "filterUsingTasks": filter_using_tasks,
                "experimentalTaskCommand": true
            },
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "test": { "dependsOn": ["build"] },
                "//#test": { "dependsOn": ["util#build"] },
                "//#root-build": { "dependsOn": ["util#build"] },
                "//#root-cmd": {
                    "command": ["node", "-e", "require('fs').writeFileSync('root-cmd.txt', 'ok')"],
                    "dependsOn": ["util#build"],
                    "outputs": []
                },
                "//#root-orch": { "dependsOn": ["util#build"] },
                "//#root-empty": { "dependsOn": ["another#test"] },
                "//#root-optout": { "command": null, "outputs": [] }
            }
        });
        repo.write_file(
            "turbo.json",
            serde_json::to_string_pretty(&turbo_json).unwrap(),
        )
        .unwrap();
        repo.commit_all("root entrypoint fixture").unwrap();
    };

    for filter_using_tasks in [false, true] {
        write_turbo_json(filter_using_tasks);

        assert_eq!(
            dry_tasks(&repo, &["//#root-build"]),
            HashSet::from(["//#root-build".to_string(), "util#build".to_string()]),
            "explicit root script task selects itself and dependencies \
             (filterUsingTasks={filter_using_tasks})"
        );
        assert_eq!(
            dry_tasks(&repo, &["root-build", "--filter=//"]),
            HashSet::from(["//#root-build".to_string(), "util#build".to_string()]),
            "root package filter selects root task with script \
             (filterUsingTasks={filter_using_tasks})"
        );
        assert_eq!(
            dry_tasks(&repo, &["//#root-orch"]),
            HashSet::from(["//#root-orch".to_string(), "util#build".to_string()]),
            "scriptless root orchestration task keeps runnable dependency branch \
             (filterUsingTasks={filter_using_tasks})"
        );
        assert_eq!(
            dry_tasks(&repo, &["//#root-empty"]),
            HashSet::from([
                "//#root-empty".to_string(),
                "another#test".to_string(),
                "another#build".to_string(),
            ]),
            "fully scriptless root orchestration graph is preserved \
             (filterUsingTasks={filter_using_tasks})"
        );
        assert!(
            dry_tasks(&repo, &["test", "--filter=//"]).is_empty(),
            "unqualified task filtered to root skips scriptless root task \
             (filterUsingTasks={filter_using_tasks})"
        );
    }

    let cmd_run = repo
        .run(&["run", "//#root-cmd", "--output-logs=none"])
        .expect("root command override run should succeed");
    assert_eq!(cmd_run.exit_code(), 0);
    assert_eq!(cmd_run.success(), 2);
    assert!(
        task_command(&cmd_run, "//#root-cmd").contains("root-cmd.txt"),
        "root command override should appear in task summary"
    );
    assert_eq!(
        fs::read_to_string(repo.root().join("root-cmd.txt")).unwrap(),
        "ok"
    );

    let optout_dry = repo
        .run(&["run", "//#root-optout", "--dry=json"])
        .expect("root opt-out dry run should succeed");
    assert_eq!(task_command(&optout_dry, "//#root-optout"), "<OPT OUT>");

    let optout_run = repo
        .run(&["run", "//#root-optout", "--output-logs=none"])
        .expect("root opt-out run should succeed");
    assert_eq!(optout_run.exit_code(), 0);
    assert_eq!(optout_run.attempted(), 0);
    assert!(optout_run.task("//#root-optout").is_none());
    assert!(
        !repo.root().join("root-optout.txt").exists(),
        "opted-out root script must not execute"
    );
}

#[test]
fn excluded_dependency_does_not_execute() {
    let repo = command_repo(r#"{"tasks":{"build":{"dependsOn":["^build"]}}}"#);
    let root = repo.root();

    for (directory, dependency) in [
        ("packages/another", None),
        ("packages/util", Some("another")),
        ("apps/my-app", Some("util")),
    ] {
        let path = root.join(directory);
        let mut package: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path.join("package.json")).unwrap()).unwrap();
        package["scripts"]["build"] = serde_json::json!("node build.js");
        if let Some(dependency) = dependency {
            package["dependencies"] = serde_json::json!({ dependency: "*" });
        }
        fs::write(path.join("package.json"), package.to_string()).unwrap();
        let check_order = if directory == "apps/my-app" {
            "if (!fs.existsSync('../../packages/util/ran.txt')) throw new Error('util must build \
             first');"
        } else {
            ""
        };
        fs::write(
            path.join("build.js"),
            format!(
                "const fs = require('fs'); {check_order} fs.writeFileSync('ran.txt', 'built');"
            ),
        )
        .unwrap();
    }

    for (definition, should_run) in [
        (serde_json::json!({ "extends": false }), false),
        (
            serde_json::json!({ "extends": false, "cache": false }),
            true,
        ),
    ] {
        repo.write_file(
            "packages/another/turbo.json",
            serde_json::json!({ "extends": ["//"], "tasks": { "build": definition } }).to_string(),
        )
        .unwrap();

        for selector in [None, Some("--filter=my-app")] {
            let mut dry_args = vec!["run", "build", "--dry=json"];
            dry_args.extend(selector);
            let dry = repo.run(&dry_args).expect("excluded dependency dry run");
            assert_eq!(
                task_command(&dry, "another#build"),
                if should_run {
                    "node build.js"
                } else {
                    "<OPT OUT>"
                }
            );

            let mut args = vec!["run", "build", "--force", "--output-logs=none"];
            args.extend(selector);
            let outcome = repo.run(&args).expect("excluded dependency run succeeds");
            assert_eq!(outcome.exit_code(), 0);
            assert_eq!(outcome.task("another#build").is_some(), should_run);
            assert_eq!(outcome.success(), if should_run { 3 } else { 2 });

            for directory in ["packages/another", "packages/util", "apps/my-app"] {
                let marker = root.join(directory).join("ran.txt");
                assert_eq!(
                    marker.exists(),
                    directory != "packages/another" || should_run,
                    "unexpected execution state for {directory} (should_run={should_run}, \
                     selector={selector:?})"
                );
                if marker.exists() {
                    fs::remove_file(marker).unwrap();
                }
            }
        }
    }
}

#[test]
fn command_opt_out_is_a_no_op() {
    let repo = command_repo(
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "build": { "outputs": [] },
                "util#build": { "command": null }
            }
        }"#,
    );
    let util_pkg = repo.root().join("packages/util/package.json");
    let mut pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&util_pkg).unwrap()).unwrap();
    pkg["scripts"]["build"] = "node -e \"require('fs').writeFileSync('ran.txt', 'script')\"".into();
    fs::write(&util_pkg, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
    repo.commit_all("marker build script").unwrap();

    let dry = repo
        .run(&["run", "build", "--filter=util", "--dry=json"])
        .expect("opt-out dry run should succeed");
    assert_eq!(task_command(&dry, "util#build"), "<OPT OUT>");

    let outcome = repo
        .run(&["run", "build", "--filter=util", "--output-logs=none"])
        .expect("opt-out run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.attempted(), 0);
    assert!(outcome.task("util#build").is_none());
    assert!(
        !repo.root().join("packages/util/ran.txt").exists(),
        "opted-out task must not run its script"
    );
}

#[test]
fn unscoped_command_shadowed_by_script() {
    let repo = command_repo(
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "build": {
                    "command": ["node", "-e", "require('fs').writeFileSync('ran.txt', 'from-default')"],
                    "outputs": []
                }
            }
        }"#,
    );
    let util_pkg = repo.root().join("packages/util/package.json");
    let mut pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&util_pkg).unwrap()).unwrap();
    pkg["scripts"]["build"] =
        "node -e \"require('fs').writeFileSync('ran.txt', 'from-script')\"".into();
    fs::write(&util_pkg, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
    repo.commit_all("script shadows unscoped command").unwrap();

    let outcome = repo
        .run(&["run", "build", "--filter=util", "--output-logs=none"])
        .expect("run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.success(), 1);
    assert!(task_command(&outcome, "util#build").contains("from-script"));
    assert_eq!(
        fs::read_to_string(repo.root().join("packages/util/ran.txt")).unwrap(),
        "from-script"
    );
}

#[test]
fn per_toolchain_map_fans_out() {
    let repo = command_repo(
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "greet": {
                    "command": {
                        "javascript": ["node", "-e", "require('fs').writeFileSync('ran.txt', 'from-map')"]
                    },
                    "outputs": []
                }
            }
        }"#,
    );

    let outcome = repo
        .run(&["run", "greet", "--filter=util", "--output-logs=none"])
        .expect("per-toolchain map run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.success(), 1);
    assert!(task_command(&outcome, "util#greet").contains("from-map"));
    assert_eq!(
        fs::read_to_string(repo.root().join("packages/util/ran.txt")).unwrap(),
        "from-map"
    );
}

#[test]
fn command_change_invalidates_cache() {
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("ran.txt");
    let marker_js = serde_json::to_string(&marker.to_string_lossy().to_string()).unwrap();
    let turbo_json = |arg: &str| {
        let script = format!("require('fs').writeFileSync({marker_js}, '{arg}')");
        serde_json::json!({
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "util#build": {
                    "command": ["node", "-e", script],
                    "outputs": []
                }
            }
        })
        .to_string()
    };
    let repo = command_repo(&turbo_json("first"));

    let first = repo
        .run(&["run", "build", "--filter=util", "--output-logs=none"])
        .expect("first run should succeed");
    assert_eq!(first.exit_code(), 0);
    assert_eq!((first.cached(), first.success()), (0, 1));
    assert_eq!(
        first.task("util#build").unwrap().shared.cache.status(),
        CacheOutcome::Miss
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "first");
    let first_hash = task_hash(&first, "util#build");

    let second = repo
        .run(&["run", "build", "--filter=util", "--output-logs=none"])
        .expect("second run should hit cache");
    assert_eq!(second.exit_code(), 0);
    assert_eq!((second.cached(), second.attempted()), (1, 1));
    assert!(second.full_turbo());
    assert_eq!(
        second.task("util#build").unwrap().shared.cache.status(),
        CacheOutcome::Hit
    );
    assert_eq!(task_hash(&second, "util#build"), first_hash);

    repo.write_file("turbo.json", turbo_json("second")).unwrap();
    repo.commit_all("change command").unwrap();

    let third = repo
        .run(&["run", "build", "--filter=util", "--output-logs=none"])
        .expect("changed command should miss cache and execute");
    assert_eq!(third.exit_code(), 0);
    assert_eq!((third.cached(), third.success()), (0, 1));
    assert_eq!(
        third.task("util#build").unwrap().shared.cache.status(),
        CacheOutcome::Miss
    );
    assert_ne!(task_hash(&third, "util#build"), first_hash);
    assert!(task_command(&third, "util#build").contains("second"));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "second");
}

#[test]
fn per_toolchain_map_resolves_js_and_rust_toolchains() {
    let repo = TestRepo::builder()
        .fixture("basic_monorepo")
        .package_manager("npm@10.5.0")
        .file(
            "Cargo.toml",
            r#"[workspace]
resolver = "2"
members = ["rust-pkg"]

[workspace.metadata]
name = "cargo-workspace"
"#,
        )
        .file(
            "rust-pkg/Cargo.toml",
            r#"[package]
name = "rust-pkg"
version = "0.1.0"
edition = "2021"
"#,
        )
        .file("rust-pkg/src/lib.rs", "pub fn library() {}\n")
        .file(
            "turbo.json",
            r#"{
                "futureFlags": {
                    "experimentalCargoWorkspaces": true,
                    "experimentalTaskCommand": true
                },
                "tasks": {
                    "custom-check": {
                        "command": {
                            "javascript": ["echo", "JS_CUSTOM"],
                            "rust": ["echo", "RUST_CUSTOM"]
                        }
                    }
                }
            }"#,
        )
        .build()
        .expect("build mixed js/rust repository");

    let outcome = repo
        .run(&["run", "custom-check", "--dry=json"])
        .expect("mixed js/rust dry run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(
        task_command(&outcome, "util#custom-check"),
        "echo JS_CUSTOM"
    );
    assert_eq!(
        task_command(&outcome, "rust-pkg#custom-check"),
        "echo RUST_CUSTOM"
    );
}

#[test]
fn per_toolchain_map_resolves_rust_and_go_toolchains() {
    if !turborepo_testkit::require_tool("go") {
        return;
    }

    let repo = TestRepo::builder()
        .git(GitSetup::Minimal)
        .file(
            "Cargo.toml",
            r#"[workspace]
resolver = "2"
members = ["rust-pkg"]

[workspace.metadata]
name = "cargo-workspace"
"#,
        )
        .file(
            "rust-pkg/Cargo.toml",
            r#"[package]
name = "rust-pkg"
version = "0.1.0"
edition = "2021"
"#,
        )
        .file("rust-pkg/src/lib.rs", "pub fn library() {}\n")
        .file("go.work", "go 1.22\n\nuse ./go-pkg\n")
        .file("go-pkg/go.mod", "module example.com/go-pkg\n\ngo 1.22\n")
        .file("go-pkg/main.go", "package main\n\nfunc main() {}\n")
        .file(
            "turbo.json",
            r#"{
                "futureFlags": {
                    "experimentalCargoWorkspaces": true,
                    "experimentalGoWorkspaces": true,
                    "experimentalTaskCommand": true
                },
                "tasks": {
                    "custom-check": {
                        "command": {
                            "rust": ["echo", "RUST_CUSTOM"],
                            "go": ["echo", "GO_CUSTOM"]
                        }
                    }
                }
            }"#,
        )
        .build()
        .expect("build mixed rust/go repository");

    let outcome = repo
        .run(&["run", "custom-check", "--dry=json"])
        .expect("mixed rust/go dry run should succeed");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(
        task_command(&outcome, "rust-pkg#custom-check"),
        "echo RUST_CUSTOM"
    );
    assert_eq!(
        task_command(&outcome, "go-pkg#custom-check"),
        "echo GO_CUSTOM"
    );
}
