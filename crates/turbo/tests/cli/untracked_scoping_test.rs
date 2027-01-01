#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{git, run_turbo, setup};

const PLAIN_TURBO_JSON: &str = r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#;

fn setup_repo(dir: &Path, turbo_json: &str) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();
    fs::write(dir.join("turbo.json"), turbo_json).unwrap();
    git(dir, &["add", "."]);
    git(
        dir,
        &[
            "commit",
            "-m",
            "configure turbo.json",
            "--quiet",
            "--allow-empty",
        ],
    );
}

fn task_hashes(dir: &Path, args: &[&str]) -> Vec<(String, String)> {
    let mut full_args = vec!["run"];
    full_args.extend_from_slice(args);
    full_args.push("--dry=json");
    let output = run_turbo(dir, &full_args);
    assert!(
        output.status.success(),
        "turbo {:?} failed: {}",
        full_args,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid dry=json output: {e}\n{stdout}"));
    json["tasks"]
        .as_array()
        .expect("tasks array in dry=json output")
        .iter()
        .map(|task| {
            (
                task["taskId"].as_str().expect("taskId").to_string(),
                task["hash"]
                    .as_str()
                    .unwrap_or_else(|| panic!("hash missing for {}", task["taskId"]))
                    .to_string(),
            )
        })
        .collect()
}

fn hash_of(hashes: &[(String, String)], task_id: &str) -> String {
    hashes
        .iter()
        .find(|(id, _)| id == task_id)
        .unwrap_or_else(|| panic!("missing {task_id} in {hashes:?}"))
        .1
        .clone()
}

#[test]
fn scoped_run_hashes_untracked_files_identically_to_whole_repo_scan() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(tempdir.path(), PLAIN_TURBO_JSON);

    // Replace util's build script with a failing command so scoped dry runs
    // prove they compute hashes without executing the task.
    let package_json = tempdir.path().join("packages/util/package.json");
    let mut package: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&package_json).unwrap()).unwrap();
    package["scripts"]["build"] = serde_json::json!("exit 1");
    fs::write(
        &package_json,
        serde_json::to_string_pretty(&package).unwrap(),
    )
    .unwrap();
    git(tempdir.path(), &["add", "packages/util/package.json"]);
    git(
        tempdir.path(),
        &[
            "commit",
            "-m",
            "make util build fail if executed",
            "--quiet",
        ],
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util source v1",
    )
    .unwrap();
    fs::write(
        tempdir
            .path()
            .join("apps")
            .join("my-app")
            .join("untracked-app.txt"),
        "untracked app file",
    )
    .unwrap();
    fs::write(tempdir.path().join("untracked-root.txt"), "root untracked").unwrap();

    let scoped = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full = task_hashes(tempdir.path(), &["util#build"]);
    assert_eq!(
        hash_of(&scoped, "util#build"),
        hash_of(&full, "util#build"),
        "scoped scan must discover the same untracked files as the whole-repo scan"
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util source v2",
    )
    .unwrap();
    let changed = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    assert_ne!(
        hash_of(&scoped, "util#build"),
        hash_of(&changed, "util#build"),
        "untracked file inside the package inputs must affect the hash"
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util source v1",
    )
    .unwrap();
    git(tempdir.path(), &["add", "packages/util/untracked.ts"]);
    git(
        tempdir.path(),
        &["commit", "-m", "track untracked.ts", "--quiet"],
    );
    let tracked = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    assert_eq!(
        hash_of(&scoped, "util#build"),
        hash_of(&tracked, "util#build"),
        "untracked-discovered and tracked-clean hashes must match"
    );
}

#[test]
fn scoped_run_covers_untracked_files_in_nested_packages() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(tempdir.path(), PLAIN_TURBO_JSON);

    let inner = tempdir.path().join("packages").join("group").join("inner");
    fs::create_dir_all(inner.join("src")).unwrap();
    fs::write(
        inner.join("package.json"),
        r#"{ "name": "inner", "version": "1.0.0", "scripts": { "build": "echo inner" } }"#,
    )
    .unwrap();
    fs::write(inner.join("src").join("new.ts"), "nested untracked v1").unwrap();
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("group")
            .join("sibling.txt"),
        "outside any package",
    )
    .unwrap();

    let scoped = task_hashes(tempdir.path(), &["build", "--filter=inner", "--only"]);
    let full = task_hashes(tempdir.path(), &["inner#build"]);
    assert_eq!(
        hash_of(&scoped, "inner#build"),
        hash_of(&full, "inner#build"),
        "scoped scan must cover nested package directories"
    );

    fs::write(inner.join("src").join("new.ts"), "nested untracked v2").unwrap();
    let changed = task_hashes(tempdir.path(), &["build", "--filter=inner", "--only"]);
    assert_ne!(
        hash_of(&scoped, "inner#build"),
        hash_of(&changed, "inner#build"),
        "untracked file inside the nested package must affect the hash"
    );
}

#[test]
fn scoped_scan_respects_ancestor_and_nested_gitignore_rules() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(tempdir.path(), PLAIN_TURBO_JSON);

    fs::write(
        tempdir.path().join("packages").join(".gitignore"),
        "*.secret\n",
    )
    .unwrap();
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join(".gitignore"),
        "local-only.txt\n",
    )
    .unwrap();
    git(tempdir.path(), &["add", "."]);
    git(
        tempdir.path(),
        &["commit", "-m", "add gitignores", "--quiet"],
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("normal.txt"),
        "hashed",
    )
    .unwrap();
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("leaked.secret"),
        "ignored by the ancestor .gitignore",
    )
    .unwrap();
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("local-only.txt"),
        "ignored by the package .gitignore",
    )
    .unwrap();

    let with_ignored = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full = task_hashes(tempdir.path(), &["util#build"]);
    assert_eq!(
        hash_of(&with_ignored, "util#build"),
        hash_of(&full, "util#build"),
        "scoped and whole-repo scans must apply the same gitignore rules"
    );

    fs::remove_file(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("leaked.secret"),
    )
    .unwrap();
    fs::remove_file(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("local-only.txt"),
    )
    .unwrap();
    let without_ignored = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    assert_eq!(
        hash_of(&with_ignored, "util#build"),
        hash_of(&without_ignored, "util#build"),
        "gitignored untracked files must not be hashed in scoped mode"
    );

    fs::remove_file(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("normal.txt"),
    )
    .unwrap();
    let without_normal = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    assert_ne!(
        hash_of(&with_ignored, "util#build"),
        hash_of(&without_normal, "util#build"),
        "non-ignored untracked files must be hashed in scoped mode"
    );
}

#[test]
fn global_dependencies_hash_identically_across_filtered_and_whole_repo_runs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(
        tempdir.path(),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "globalDependencies": ["global-dep.txt"],
  "tasks": {
    "build": {
      "outputs": []
    }
  }
}"#,
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util",
    )
    .unwrap();
    fs::write(tempdir.path().join("global-dep.txt"), "global v1").unwrap();

    let filtered_v1 = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full_v1 = task_hashes(tempdir.path(), &["util#build"]);
    assert_eq!(
        hash_of(&filtered_v1, "util#build"),
        hash_of(&full_v1, "util#build"),
        "filtered run with globalDependencies must match whole-repo hash"
    );

    fs::write(tempdir.path().join("global-dep.txt"), "global v2").unwrap();
    let filtered_v2 = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full_v2 = task_hashes(tempdir.path(), &["util#build"]);
    assert_ne!(
        hash_of(&filtered_v1, "util#build"),
        hash_of(&filtered_v2, "util#build"),
        "mutating untracked globalDependencies file must change the filtered task hash"
    );
    assert_eq!(
        hash_of(&filtered_v2, "util#build"),
        hash_of(&full_v2, "util#build"),
    );
}

#[test]
fn turbo_root_inputs_hash_identically_across_filtered_and_whole_repo_runs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(
        tempdir.path(),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "inputs": ["$TURBO_DEFAULT$", "$TURBO_ROOT$/root-input.txt"],
      "outputs": []
    }
  }
}"#,
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util",
    )
    .unwrap();
    fs::write(tempdir.path().join("root-input.txt"), "root input v1").unwrap();

    let filtered_v1 = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full_v1 = task_hashes(tempdir.path(), &["util#build"]);
    assert_eq!(
        hash_of(&filtered_v1, "util#build"),
        hash_of(&full_v1, "util#build"),
        "filtered run with $TURBO_ROOT$ inputs must match whole-repo hash"
    );

    fs::write(tempdir.path().join("root-input.txt"), "root input v2").unwrap();
    let filtered_v2 = task_hashes(tempdir.path(), &["build", "--filter=util", "--only"]);
    let full_v2 = task_hashes(tempdir.path(), &["util#build"]);
    assert_ne!(
        hash_of(&filtered_v1, "util#build"),
        hash_of(&filtered_v2, "util#build"),
        "mutating untracked $TURBO_ROOT$ input must change the filtered task hash"
    );
    assert_eq!(
        hash_of(&filtered_v2, "util#build"),
        hash_of(&full_v2, "util#build"),
    );
}

#[test]
fn participating_root_tasks_hash_identically_across_filtered_and_whole_repo_runs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(
        tempdir.path(),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "outputs": []
    },
    "//#root-build": {
      "inputs": ["root-task-input.txt"],
      "outputs": []
    }
  }
}"#,
    );

    let root_pkg_path = tempdir.path().join("package.json");
    let mut root_pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&root_pkg_path).unwrap()).unwrap();
    root_pkg["scripts"]["root-build"] = serde_json::json!("echo root");
    fs::write(
        &root_pkg_path,
        serde_json::to_string_pretty(&root_pkg).unwrap(),
    )
    .unwrap();
    git(tempdir.path(), &["add", "package.json"]);
    git(
        tempdir.path(),
        &["commit", "-m", "add root-build script", "--quiet"],
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util",
    )
    .unwrap();
    fs::write(tempdir.path().join("root-task-input.txt"), "root task v1").unwrap();

    let filtered_v1 = task_hashes(tempdir.path(), &["//#root-build", "--filter=util"]);
    let full_v1 = task_hashes(tempdir.path(), &["//#root-build"]);
    assert_eq!(
        hash_of(&filtered_v1, "//#root-build"),
        hash_of(&full_v1, "//#root-build"),
        "participating root task must hash identically with and without package filters"
    );

    fs::write(tempdir.path().join("root-task-input.txt"), "root task v2").unwrap();
    let filtered_v2 = task_hashes(tempdir.path(), &["//#root-build", "--filter=util"]);
    let full_v2 = task_hashes(tempdir.path(), &["//#root-build"]);
    assert_ne!(
        hash_of(&filtered_v1, "//#root-build"),
        hash_of(&filtered_v2, "//#root-build"),
        "mutating untracked root task input must change the filtered root task hash"
    );
    assert_eq!(
        hash_of(&filtered_v2, "//#root-build"),
        hash_of(&full_v2, "//#root-build"),
    );
}

#[test]
fn affected_runs_select_affected_tasks_and_hash_untracked_files() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(tempdir.path(), PLAIN_TURBO_JSON);
    git(tempdir.path(), &["checkout", "-b", "my-branch"]);
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("change.txt"),
        "changed on my-branch",
    )
    .unwrap();
    git(tempdir.path(), &["add", "."]);
    git(tempdir.path(), &["commit", "-m", "change util", "--quiet"]);

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked v1",
    )
    .unwrap();

    let affected_v1 = task_hashes(tempdir.path(), &["build", "--affected"]);
    let full_v1 = task_hashes(tempdir.path(), &["util#build"]);
    assert!(
        affected_v1.iter().any(|(id, _)| id == "util#build"),
        "expected util#build to be affected: {affected_v1:?}"
    );
    assert_eq!(
        hash_of(&affected_v1, "util#build"),
        hash_of(&full_v1, "util#build"),
    );

    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked v2",
    )
    .unwrap();
    let affected_v2 = task_hashes(tempdir.path(), &["build", "--affected"]);
    let full_v2 = task_hashes(tempdir.path(), &["util#build"]);
    assert_ne!(
        hash_of(&affected_v1, "util#build"),
        hash_of(&affected_v2, "util#build"),
    );
    assert_eq!(
        hash_of(&affected_v2, "util#build"),
        hash_of(&full_v2, "util#build"),
    );
}

#[test]
fn exclude_only_filters_select_remaining_tasks_and_hash_untracked_files() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_repo(tempdir.path(), PLAIN_TURBO_JSON);
    fs::write(
        tempdir
            .path()
            .join("apps")
            .join("my-app")
            .join("untracked.ts"),
        "untracked app v1",
    )
    .unwrap();
    fs::write(
        tempdir
            .path()
            .join("packages")
            .join("util")
            .join("untracked.ts"),
        "untracked util",
    )
    .unwrap();

    let excluded_v1 = task_hashes(tempdir.path(), &["build", "--filter=!util"]);
    let full_v1 = task_hashes(tempdir.path(), &["my-app#build"]);
    assert!(
        excluded_v1.iter().any(|(id, _)| id == "my-app#build"),
        "expected my-app#build to run: {excluded_v1:?}"
    );
    assert!(
        !excluded_v1.iter().any(|(id, _)| id == "util#build"),
        "util was excluded: {excluded_v1:?}"
    );
    assert_eq!(
        hash_of(&excluded_v1, "my-app#build"),
        hash_of(&full_v1, "my-app#build"),
    );

    fs::write(
        tempdir
            .path()
            .join("apps")
            .join("my-app")
            .join("untracked.ts"),
        "untracked app v2",
    )
    .unwrap();
    let excluded_v2 = task_hashes(tempdir.path(), &["build", "--filter=!util"]);
    let full_v2 = task_hashes(tempdir.path(), &["my-app#build"]);
    assert_ne!(
        hash_of(&excluded_v1, "my-app#build"),
        hash_of(&excluded_v2, "my-app#build"),
        "mutating untracked file in my-app must change the exclude-only hash"
    );
    assert_eq!(
        hash_of(&excluded_v2, "my-app#build"),
        hash_of(&full_v2, "my-app#build"),
    );
}

#[test]
fn watch_runs_hash_untracked_files_throughout_the_session() {
    let tempdir = tempfile::tempdir().unwrap();
    let test_dir = tempdir.path();

    setup::copy_fixture("watch_test", test_dir).unwrap();
    setup::setup_git(test_dir).unwrap();

    let gitignore = test_dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str(".markers/\n");
    fs::write(&gitignore, gi).unwrap();
    git(test_dir, &["add", "."]);
    git(test_dir, &["commit", "-m", "ignore markers", "--quiet"]);

    fs::write(
        test_dir
            .join("packages")
            .join("a")
            .join("untracked-input.txt"),
        "untracked input v1",
    )
    .unwrap();

    let marker_count = |expected: usize, timeout: std::time::Duration| {
        let marker_dir = test_dir.join("packages").join("a").join(".markers");
        let start = std::time::Instant::now();
        loop {
            let count = fs::read_dir(&marker_dir)
                .map(|entries| entries.count())
                .unwrap_or(0);
            if count >= expected {
                return count;
            }
            if start.elapsed() > timeout {
                return count;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };

    let turbo_bin = assert_cmd::cargo::cargo_bin("turbo");
    let config_dir = test_dir.join(".turbo").join("test-config");
    fs::create_dir_all(&config_dir).unwrap();
    let mut cmd = std::process::Command::new(turbo_bin);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    for key in crate::common::ambient_turbo_env_keys() {
        cmd.env_remove(&key);
    }
    cmd.env("TURBO_GLOBAL_WARNING_DISABLED", "1")
        .env("TURBO_PRINT_VERSION_DISABLED", "1")
        .env("DO_NOT_TRACK", "1")
        .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
        .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")
        .env("TURBO_CONFIG_DIR_PATH", &config_dir)
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .current_dir(test_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .args(["watch", "build", "--filter=pkg-a"]);
    let child = cmd.spawn().expect("failed to spawn turbo watch");

    fn stop_watch(child: &mut std::process::Child) {
        #[cfg(unix)]
        {
            let pgid = nix::unistd::Pid::from_raw(-(child.id() as i32));
            let _ = nix::sys::signal::kill(pgid, nix::sys::signal::Signal::SIGTERM);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = nix::sys::signal::kill(pgid, nix::sys::signal::Signal::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    struct WatchGuard(Option<std::process::Child>);
    impl Drop for WatchGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                stop_watch(&mut child);
            }
        }
    }

    let mut guard = WatchGuard(Some(child));

    let after_initial = marker_count(1, std::time::Duration::from_secs(30));
    assert!(
        after_initial >= 1,
        "initial watch run did not execute within timeout"
    );

    fs::write(
        test_dir.join("packages").join("a").join("untracked-2.txt"),
        "untracked input v2",
    )
    .unwrap();
    let after_untracked = marker_count(after_initial + 1, std::time::Duration::from_secs(30));
    assert!(
        after_untracked > after_initial,
        "untracked file change did not trigger a rebuild"
    );

    fs::write(
        test_dir.join("packages").join("a").join("src.js"),
        "module.exports = { a: 43 };\n",
    )
    .unwrap();
    git(test_dir, &["add", "."]);
    git(test_dir, &["commit", "-m", "change src", "--quiet"]);
    let after_tracked = marker_count(after_untracked + 1, std::time::Duration::from_secs(30));
    assert!(
        after_tracked > after_untracked,
        "tracked file change did not trigger a rebuild"
    );

    if let Some(mut child) = guard.0.take() {
        stop_watch(&mut child);
    }
}
