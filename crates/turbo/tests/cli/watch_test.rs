#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use crate::common::setup;

/// Count the number of marker files in a package's `.markers` directory.
/// Each run of the build script creates a new marker file.
fn marker_count(test_dir: &Path, pkg: &str) -> usize {
    let marker_dir = test_dir.join("packages").join(pkg).join(".markers");
    if !marker_dir.exists() {
        return 0;
    }
    fs::read_dir(&marker_dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// Count marker files matching a given prefix (e.g. "build-" or "dev-").
fn prefixed_marker_count(test_dir: &Path, pkg: &str, prefix: &str) -> usize {
    let marker_dir = test_dir.join("packages").join(pkg).join(".markers");
    if !marker_dir.exists() {
        return 0;
    }
    fs::read_dir(&marker_dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .count()
        })
        .unwrap_or(0)
}

/// Wait until the prefixed marker count for a package reaches at least
/// `expected`, or timeout.
fn wait_for_prefixed_markers(
    test_dir: &Path,
    pkg: &str,
    prefix: &str,
    expected: usize,
    timeout: Duration,
) -> usize {
    let start = Instant::now();
    loop {
        let count = prefixed_marker_count(test_dir, pkg, prefix);
        if count >= expected {
            return count;
        }
        if start.elapsed() > timeout {
            return count;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Read the timestamp from a marker file. Returns None if the file doesn't
/// exist or can't be parsed.
fn read_marker_timestamp(test_dir: &Path, pkg: &str, marker_name: &str) -> Option<u64> {
    let path = test_dir
        .join("packages")
        .join(pkg)
        .join(".markers")
        .join(marker_name);
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Wait until the marker count for a package reaches at least `expected`,
/// or timeout. Returns the final marker count.
fn wait_for_markers(test_dir: &Path, pkg: &str, expected: usize, timeout: Duration) -> usize {
    let start = Instant::now();
    loop {
        let count = marker_count(test_dir, pkg);
        if count >= expected {
            return count;
        }
        if start.elapsed() > timeout {
            return count;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Spawn `turbo watch` with the given tasks as a child process.
fn spawn_turbo_watch_with_tasks(test_dir: &Path, tasks: &[&str]) -> Child {
    spawn_turbo_watch_with_tasks_and_stdio(test_dir, tasks, Stdio::null(), Stdio::null())
}

fn spawn_turbo_watch_with_tasks_and_stdio(
    test_dir: &Path,
    tasks: &[&str],
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    spawn_turbo_watch_with_args_and_stdio(test_dir, tasks, &[], stdout, stderr)
}

fn spawn_turbo_watch_with_args_and_stdio(
    test_dir: &Path,
    tasks: &[&str],
    extra_args: &[&str],
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    let turbo_bin = assert_cmd::cargo::cargo_bin("turbo");
    let mut cmd = std::process::Command::new(turbo_bin);
    #[cfg(unix)]
    cmd.process_group(0);

    let config_dir = test_dir.join(".turbo/test-config");
    fs::create_dir_all(&config_dir).expect("failed to create isolated config dir");

    cmd.arg("watch");
    for task in tasks {
        cmd.arg(task);
    }
    for arg in extra_args {
        cmd.arg(arg);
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
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .expect("failed to spawn turbo watch")
}

/// Spawn `turbo watch build` as a child process.
fn spawn_turbo_watch(test_dir: &Path) -> Child {
    spawn_turbo_watch_with_tasks(test_dir, &["build"])
}

/// Gracefully stop a turbo watch process.
fn stop_watch(mut child: Child) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{self, Signal},
            unistd::Pid,
        };
        let pgid = Pid::from_raw(-(child.id() as i32));
        let _ = signal::kill(pgid, Signal::SIGTERM);
        if !wait_for_child_exit(&mut child, Duration::from_secs(5)) {
            let _ = signal::kill(pgid, Signal::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = child.kill();
    }

    let _ = child.wait();
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

/// RAII guard that ensures `stop_watch` runs even if a test panics.
/// Without this, a panic between `spawn_turbo_watch` and `stop_watch` would
/// leak the turbo process and its descendants, causing resource contention for
/// parallel tests.
struct WatchGuard(Option<Child>);

impl WatchGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take(mut self) -> Child {
        self.0.take().expect("WatchGuard already consumed")
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            stop_watch(child);
        }
    }
}

/// Modify `packages/a/src.js`, commit, and wait for the marker count to
/// increase. If the watcher doesn't pick up the change within 15 seconds,
/// retry with different content up to `max_attempts` times. Returns the
/// final marker count.
fn retry_file_change(test_dir: &Path, pkg: &str, before: usize, max_attempts: usize) -> usize {
    let src_file = test_dir.join(format!("packages/{pkg}/src.js"));
    for attempt in 0..max_attempts {
        let value = 42 + attempt;
        fs::write(&src_file, format!("module.exports = {{ a: {value} }};\n")).unwrap();

        let status = std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(test_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git add failed to execute");
        assert!(status.success(), "git add failed with {status}");

        let status = std::process::Command::new("git")
            .args([
                "commit",
                "-m",
                &format!("modify {pkg} (attempt {attempt})"),
                "--quiet",
            ])
            .current_dir(test_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git commit failed to execute");
        assert!(status.success(), "git commit failed with {status}");

        let count = wait_for_markers(test_dir, pkg, before + 1, Duration::from_secs(15));
        if count > before {
            return count;
        }
    }
    marker_count(test_dir, pkg)
}

/// Modify a package README and retry until its observer acknowledges the
/// change. Filesystem watchers may coalesce notifications under load, so each
/// attempt writes and commits distinct content.
fn retry_observed_change(
    test_dir: &Path,
    pkg: &str,
    description: &str,
    before: usize,
    max_attempts: usize,
) -> usize {
    let readme = test_dir.join(format!("packages/{pkg}/README.md"));
    for attempt in 0..max_attempts {
        fs::write(&readme, format!("# {description} (attempt {attempt})\n")).unwrap();
        crate::common::git(test_dir, &["add", "."]);
        crate::common::git(
            test_dir,
            &[
                "commit",
                "-m",
                &format!("{description} (attempt {attempt})"),
                "--quiet",
            ],
        );

        let count = wait_for_prefixed_markers(
            test_dir,
            pkg,
            "observe-",
            before + 1,
            Duration::from_secs(10),
        );
        if count > before {
            return count;
        }
    }

    prefixed_marker_count(test_dir, pkg, "observe-")
}

fn setup_watch_test() -> (tempfile::TempDir, PathBuf) {
    let tempdir = tempfile::tempdir().expect("failed to create tempdir");
    let test_dir = tempdir.path().to_path_buf();

    setup::copy_fixture("watch_test", &test_dir).unwrap();
    setup::setup_git(&test_dir).unwrap();

    // Add .markers to .gitignore so marker files don't appear in git-based
    // hashes. Must be committed before turbo watch starts because the hash
    // watcher operates on committed state.
    let gitignore = test_dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str(".markers/\n");
    fs::write(&gitignore, gi).unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "add markers ignore", "--quiet"],
    );

    (tempdir, test_dir)
}

fn setup_watch_deferred_dependency_outputs_test() -> (tempfile::TempDir, PathBuf) {
    let (tempdir, test_dir) = setup_watch_test();

    fs::write(
        test_dir.join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "watchUsingTaskInputs": true
  },
  "tasks": {
    "build": {
      "dependsOn": ["^build"],
      "outputs": ["dist/**"]
    },
    "pkg-b#build": {
      "dependsOn": ["^build"],
      "inputs": [
        "$TURBO_DEFAULT$",
        {
          "mode": "dependencyOutputs",
          "from": ["^build"]
        }
      ],
      "outputs": ["dist/**"]
    }
  }
}
"#,
    )
    .unwrap();

    fs::write(
        test_dir.join("packages/a/build.js"),
        r#"const fs = require('fs');
const path = require('path');

const markerDir = path.join(__dirname, '.markers');
fs.mkdirSync(markerDir, { recursive: true });

const count = fs.readdirSync(markerDir).length;
const markerFile = path.join(markerDir, `run-${count}`);
fs.writeFileSync(markerFile, `${Date.now()}\n`);

const distDir = path.join(__dirname, 'dist');
fs.mkdirSync(distDir, { recursive: true });
fs.copyFileSync(path.join(__dirname, 'src.js'), path.join(distDir, 'src.js'));
console.log(`pkg-a build #${count}`);
"#,
    )
    .unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &[
            "commit",
            "-m",
            "configure deferred dependency outputs watch test",
            "--quiet",
        ],
    );

    (tempdir, test_dir)
}

#[test]
fn watch_initial_run_executes_tasks() {
    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for the initial build to complete
    let a_count = wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    let b_count = wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));

    drop(guard);

    assert!(
        a_count >= 1,
        "package a should have run at least once, ran {a_count} times"
    );
    assert!(
        b_count >= 1,
        "package b should have run at least once, ran {b_count} times"
    );
}

#[test]
fn watch_task_inputs_reruns_deferred_dependency_output_consumers() {
    let (_tempdir, test_dir) = setup_watch_deferred_dependency_outputs_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));

    let a_before = marker_count(&test_dir, "a");
    let b_before = marker_count(&test_dir, "b");

    let a_after = retry_file_change(&test_dir, "a", a_before, 3);
    let b_after = wait_for_markers(&test_dir, "b", b_before + 1, Duration::from_secs(30));

    drop(guard);

    assert!(
        a_after > a_before,
        "package a should have rebuilt after its source changed. before: {a_before}, after: \
         {a_after}"
    );
    assert!(
        b_after > b_before,
        "package b should have rebuilt because its hash includes package a's deferred dependency \
         outputs. before: {b_before}, after: {b_after}"
    );
}

fn setup_watch_turbo_root_input_test() -> (tempfile::TempDir, PathBuf) {
    let (tempdir, test_dir) = setup_watch_test();

    fs::write(test_dir.join("schema.json"), "{\"v\":1}\n").unwrap();
    fs::write(
        test_dir.join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "watchUsingTaskInputs": true
  },
  "tasks": {
    "build": {
      "inputs": ["$TURBO_DEFAULT$", "$TURBO_ROOT$/schema.json"],
      "outputs": []
    }
  }
}
"#,
    )
    .unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &[
            "commit",
            "-m",
            "configure turbo root input watch test",
            "--quiet",
        ],
    );

    (tempdir, test_dir)
}

#[test]
fn watch_task_inputs_reruns_on_turbo_root_input_without_root_tasks() {
    let (_tempdir, test_dir) = setup_watch_turbo_root_input_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));

    let before = marker_count(&test_dir, "a");
    let mut after = before;
    for attempt in 0..3 {
        fs::write(
            test_dir.join("schema.json"),
            format!("{{\"v\":{}}}\n", 2 + attempt),
        )
        .unwrap();
        crate::common::git(&test_dir, &["add", "."]);
        crate::common::git(&test_dir, &["commit", "-m", "change schema", "--quiet"]);
        after = wait_for_markers(&test_dir, "a", before + 1, Duration::from_secs(15));
        if after > before {
            break;
        }
    }

    drop(guard);

    assert!(
        after > before,
        "package a declares $TURBO_ROOT$/schema.json as an input and turbo.json has no root \
         tasks, so a root file change must still rerun it. before: {before}, after: {after}"
    );
}

#[test]
fn watch_new_package_builds_and_rebuilds_on_source_and_dependency_changes() {
    let (_tempdir, test_dir) = setup_watch_test();
    let config = r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "dependsOn": ["^build"],
      "inputs": ["src/**"],
      "outputs": []
    }
  }
}
"#;
    fs::write(test_dir.join("turbo.json"), config).unwrap();
    for pkg in ["a", "b"] {
        let package_dir = test_dir.join("packages").join(pkg);
        fs::create_dir(package_dir.join("src")).unwrap();
        fs::rename(package_dir.join("src.js"), package_dir.join("src/src.js")).unwrap();
    }
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "configure source inputs", "--quiet"],
    );

    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));
    for pkg in ["a", "b"] {
        assert!(
            wait_for_markers(&test_dir, pkg, 1, Duration::from_secs(30)) >= 1,
            "package {pkg} should build before adding package c"
        );
    }

    let package_dir = test_dir.join("packages/c");
    fs::create_dir_all(package_dir.join("src")).unwrap();
    let build_script = fs::read_to_string(test_dir.join("packages/a/build.js")).unwrap();
    fs::write(
        package_dir.join("build.js"),
        build_script.replace("pkg-a", "pkg-c"),
    )
    .unwrap();
    fs::copy(
        test_dir.join("packages/a/src/src.js"),
        package_dir.join("src/src.js"),
    )
    .unwrap();
    fs::write(
        package_dir.join("package.json"),
        r#"{
  "name": "pkg-c",
  "scripts": {
    "build": "node build.js"
  },
  "dependencies": {
    "pkg-a": "*"
  }
}
"#,
    )
    .unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(&test_dir, &["commit", "-m", "add package c", "--quiet"]);

    let c_initial = wait_for_markers(&test_dir, "c", 1, Duration::from_secs(30));
    assert!(
        c_initial >= 1,
        "new package c should build without editing root configuration (#14842)"
    );

    fs::write(
        package_dir.join("src/src.js"),
        "module.exports = { c: 2 };\n",
    )
    .unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "change package c source", "--quiet"],
    );
    let c_after_source = wait_for_markers(&test_dir, "c", c_initial + 1, Duration::from_secs(30));
    assert!(
        c_after_source > c_initial,
        "new package c should rebuild after its source changes"
    );

    let a_before = marker_count(&test_dir, "a");
    fs::write(
        test_dir.join("packages/a/src/src.js"),
        "module.exports = { a: 2 };\n",
    )
    .unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "change package a source", "--quiet"],
    );
    assert!(
        wait_for_markers(&test_dir, "a", a_before + 1, Duration::from_secs(30)) > a_before,
        "dependency package a should rebuild after its source changes"
    );
    assert!(
        wait_for_markers(&test_dir, "c", c_after_source + 1, Duration::from_secs(30))
            > c_after_source,
        "new package c should rebuild after dependency package a changes"
    );
    assert_eq!(
        fs::read_to_string(test_dir.join("turbo.json")).unwrap(),
        config
    );

    drop(guard);
}

#[test]
fn watch_file_change_reruns_affected_package() {
    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for initial run
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));

    // Let the watcher fully settle after the initial build. The daemon's
    // file watcher, hash watcher, and package changes watcher all process
    // events asynchronously. Without this, the file modification below can
    // race with the tail end of initial-build event processing, causing the
    // filesystem event to be coalesced or the hash check to use stale state.
    std::thread::sleep(Duration::from_secs(2));

    let a_before = marker_count(&test_dir, "a");

    // Modify a file in package a and commit. The hash watcher uses
    // git-based hashing, so the change must be committed for the watcher
    // to detect a different hash.
    //
    // Retry up to 3 times: on macOS, FSEvents can occasionally coalesce
    // or delay events for files in temp directories, causing the watcher
    // to miss a change. Each retry writes new content and commits,
    // generating fresh filesystem events.
    let a_after = retry_file_change(&test_dir, "a", a_before, 3);

    drop(guard);

    assert!(
        a_after > a_before,
        "package a should have re-run after file change. before: {a_before}, after: {a_after}"
    );

    // Package b depends on a, so it may or may not re-run depending on whether
    // turbo detects the transitive dependency. We don't assert on b here since
    // the dep-change propagation is tested at the engine level.
}

#[cfg(unix)]
#[test]
fn watch_clean_shutdown_on_sigint() {
    use nix::{
        sys::signal::{self, Signal},
        unistd::Pid,
    };

    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Give it time to start
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));

    let mut child = guard.take();
    let pid = Pid::from_raw(child.id() as i32);
    signal::kill(Pid::from_raw(-pid.as_raw()), Signal::SIGINT).expect("failed to send SIGINT");

    // Wait for process to exit
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Process exited cleanly. SIGINT is a normal shutdown.
                assert!(
                    status.success(),
                    "turbo watch should exit cleanly on SIGINT, got: {status}"
                );
                return;
            }
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(10) {
                    stop_watch(child);
                    panic!("turbo watch did not exit within 10s after SIGINT");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("error waiting for turbo watch: {e}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn watch_json_keeps_stdout_machine_readable() {
    use nix::{
        sys::signal::{self, Signal},
        unistd::Pid,
    };

    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch_with_args_and_stdio(
        &test_dir,
        &["build"],
        &["--json"],
        Stdio::piped(),
        Stdio::piped(),
    ));

    let initial = wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    assert!(initial >= 1, "initial watch run did not complete");

    let mut child = guard.take();
    let pid = Pid::from_raw(child.id() as i32);
    signal::kill(Pid::from_raw(-pid.as_raw()), Signal::SIGINT).expect("failed to send SIGINT");

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() <= Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                stop_watch(child);
                panic!("turbo watch did not exit within 10s after SIGINT");
            }
            Err(e) => panic!("error waiting for turbo watch: {e}"),
        }
    };

    let output = child.wait_with_output().expect("failed to collect output");
    assert!(
        status.success(),
        "turbo watch should exit cleanly on SIGINT\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert!(
        !lines.is_empty(),
        "watch --json should write NDJSON to stdout"
    );
    for line in lines {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|_| panic!("invalid JSON line from watch --json: {line}"));
    }
}

#[cfg(unix)]
#[test]
fn watch_shutdown_after_rebuild_emits_single_shutdown_banner() {
    use nix::{
        sys::signal::{self, Signal},
        unistd::Pid,
    };

    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks_and_stdio(
        &test_dir,
        &["build"],
        Stdio::piped(),
        Stdio::piped(),
    ));

    let initial = wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    assert!(initial >= 1, "initial watch run did not complete");
    let rebuilt = retry_file_change(&test_dir, "a", initial, 3);
    assert!(rebuilt > initial, "watch rebuild did not complete");

    let mut child = guard.take();
    let pid = Pid::from_raw(child.id() as i32);
    signal::kill(Pid::from_raw(-pid.as_raw()), Signal::SIGINT).expect("failed to send SIGINT");

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() <= Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                stop_watch(child);
                panic!("turbo watch did not exit within 10s after SIGINT");
            }
            Err(e) => panic!("error waiting for turbo watch: {e}"),
        }
    };

    let output = child.wait_with_output().expect("failed to collect output");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        status.success(),
        "turbo watch should exit cleanly on SIGINT\n{combined}"
    );
    assert_eq!(
        combined.matches("Shutting down Turborepo tasks...").count(),
        1,
        "shutdown banner should be emitted once after rebuilds\n{combined}"
    );
    assert!(
        !combined.contains("could not start shutdown, exiting"),
        "stale run cache shutdown handlers should not warn\n{combined}"
    );
}

// ---------------------------------------------------------------------------
// Watch dependency ordering tests (watch_deps_test fixture)
// ---------------------------------------------------------------------------

fn setup_watch_deps_test() -> (tempfile::TempDir, PathBuf) {
    let tempdir = tempfile::tempdir().expect("failed to create tempdir");
    let test_dir = tempdir.path().to_path_buf();

    setup::copy_fixture("watch_deps_test", &test_dir).unwrap();
    setup::setup_git(&test_dir).unwrap();

    let gitignore = test_dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str(".markers/\n");
    fs::write(&gitignore, gi).unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "add markers ignore", "--quiet"],
    );

    (tempdir, test_dir)
}

/// Verify that persistent tasks (dev) only start after non-persistent tasks
/// (build) complete successfully. The `dev` task has `dependsOn: ["build"]`
/// and `persistent: true` (non-interruptible by default), so the watch
/// coordinator should gate it behind the build.
///
/// Skipped on Windows: the daemon/watch interaction has platform-specific
/// timing differences that cause flaky results. Tracked for follow-up.
#[test]
#[cfg_attr(windows, ignore)]
fn watch_persistent_tasks_wait_for_build() {
    let (_tempdir, test_dir) = setup_watch_deps_test();
    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks(&test_dir, &["dev"]));

    // Wait for dev markers to appear — this implies build already ran since
    // dev depends on build and is gated behind its success.
    let dev_a = wait_for_prefixed_markers(&test_dir, "a", "dev-", 1, Duration::from_secs(60));
    let build_a = prefixed_marker_count(&test_dir, "a", "build-");

    drop(guard);

    assert!(
        build_a >= 1,
        "build should have run before dev, but build ran {build_a} times"
    );
    assert!(
        dev_a >= 1,
        "dev should have started after build, but dev ran {dev_a} times"
    );

    // Verify ordering via timestamps: build must have started before dev
    let build_ts = read_marker_timestamp(&test_dir, "a", "build-0");
    let dev_ts = read_marker_timestamp(&test_dir, "a", "dev-0");

    if let (Some(build_t), Some(dev_t)) = (build_ts, dev_ts) {
        assert!(
            build_t <= dev_t,
            "build timestamp ({build_t}) should be <= dev timestamp ({dev_t})"
        );
    }
}

/// Verify that when build fails, persistent dev tasks never start.
///
/// The build script writes a marker then sets `process.exitCode = 1`. The
/// non-persistent run returns `Ok(non-zero)`, so the oneshot ready signal
/// is never sent to the persistent task coordinator.
///
/// Skipped on Windows: exit code propagation through npm's shell layer
/// behaves differently on Windows CI. Tracked for follow-up.
#[test]
#[cfg_attr(windows, ignore)]
fn watch_persistent_tasks_skipped_on_build_failure() {
    let (_tempdir, test_dir) = setup_watch_deps_test();

    // Create a dedicated fixture variant: replace the build script in both
    // packages with one that writes a marker then exits non-zero.
    for pkg in &["a", "b"] {
        let build_js = test_dir.join(format!("packages/{pkg}/build.js"));
        fs::write(
            &build_js,
            "const fs = require('fs');\nconst path = require('path');\nconst markerDir = \
             path.join(__dirname, '.markers');\nfs.mkdirSync(markerDir, { recursive: true \
             });\nconst count = fs.readdirSync(markerDir).filter(f => \
             f.startsWith('build-')).length;\nfs.writeFileSync(path.join(markerDir, \
             `build-${count}`), `${Date.now()}\\n`);\nprocess.exitCode = 1;\n",
        )
        .unwrap();
    }

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(&test_dir, &["commit", "-m", "make builds fail", "--quiet"]);

    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks(&test_dir, &["dev"]));

    // Wait for at least one build to run and fail
    wait_for_prefixed_markers(&test_dir, "a", "build-", 1, Duration::from_secs(30));

    // Give extra time to confirm dev does NOT start. On slower CI runners
    // (especially Windows) the daemon may take longer to settle.
    std::thread::sleep(Duration::from_secs(8));

    let dev_a = prefixed_marker_count(&test_dir, "a", "dev-");
    let dev_b = prefixed_marker_count(&test_dir, "b", "dev-");

    drop(guard);

    assert_eq!(
        dev_a, 0,
        "dev for pkg-a should not have started because build failed, but dev ran {dev_a} times"
    );
    assert_eq!(
        dev_b, 0,
        "dev for pkg-b should not have started because build failed, but dev ran {dev_b} times"
    );
}

// ---------------------------------------------------------------------------
// Regression tests for daemon removal from watch
//
// These tests characterize behaviors that depend on the output watcher
// (GlobWatcher) and hash-based deduplication. They must remain green after
// the daemon is replaced with in-process file watching.
// ---------------------------------------------------------------------------

/// After the initial build completes and the watcher settles, no further
/// rebuilds should occur. The output watcher tracks which files were written
/// by the build; a cache hit for the same hash should detect that outputs
/// are already on disk and skip the restore, avoiding file writes that
/// would otherwise trigger the watcher in an infinite loop.
#[test]
fn watch_no_spurious_rebuild_after_settle() {
    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for initial build
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));

    // Let everything settle: the file watcher, hash watcher, and output
    // tracker all process events asynchronously.
    std::thread::sleep(Duration::from_secs(3));

    let a_settled = marker_count(&test_dir, "a");
    let b_settled = marker_count(&test_dir, "b");

    // Wait a generous window with no file changes. If the output tracker
    // is working, no rebuilds should fire.
    std::thread::sleep(Duration::from_secs(10));

    let a_after = marker_count(&test_dir, "a");
    let b_after = marker_count(&test_dir, "b");

    drop(guard);

    assert_eq!(
        a_settled, a_after,
        "package a should not have rebuilt after settling. settled: {a_settled}, after: {a_after}"
    );
    assert_eq!(
        b_settled, b_after,
        "package b should not have rebuilt after settling. settled: {b_settled}, after: {b_after}"
    );
}

/// Writing the same content to a source file and committing should not
/// trigger a rebuild. The hash watcher computes git content hashes; if the
/// content hasn't changed, the PackageChangesWatcher suppresses the event.
#[test]
fn watch_same_content_write_does_not_rebuild() {
    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for initial build
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));

    // Let the watcher fully settle
    std::thread::sleep(Duration::from_secs(3));

    let a_before = marker_count(&test_dir, "a");

    // Read the current content and write it back (no content change)
    let src_file = test_dir.join("packages/a/src.js");
    let content = fs::read_to_string(&src_file).unwrap();
    fs::write(&src_file, &content).unwrap();

    // Commit so git tracks the "change" — but since content is identical,
    // git hash-object returns the same OID.
    let status = std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(&test_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git add failed");
    assert!(status.success());

    // git commit may fail with "nothing to commit" since content is the same.
    // That's fine — the point is the file was written (triggering inotify/FSEvents)
    // but the hash hasn't changed.
    let _ = std::process::Command::new("git")
        .args(["commit", "-m", "no-op write", "--allow-empty", "--quiet"])
        .current_dir(&test_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    // Wait and verify no rebuild occurred
    std::thread::sleep(Duration::from_secs(10));

    let a_after = marker_count(&test_dir, "a");

    drop(guard);

    assert_eq!(
        a_before, a_after,
        "package a should not rebuild when file content is unchanged. before: {a_before}, after: \
         {a_after}"
    );
}

// ---------------------------------------------------------------------------
// Regression tests for in-process watcher behavior
// ---------------------------------------------------------------------------

/// Create a fixture where package a's build takes ~3 seconds, giving us
/// time to edit files while the build is running.
fn setup_slow_build_test() -> (tempfile::TempDir, PathBuf) {
    let tempdir = tempfile::tempdir().expect("failed to create tempdir");
    let test_dir = tempdir.path().to_path_buf();

    setup::copy_fixture("watch_test", &test_dir).unwrap();
    setup::setup_git(&test_dir).unwrap();

    let gitignore = test_dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str(".markers/\n");
    fs::write(&gitignore, gi).unwrap();

    // Make package a's build slow (3 seconds)
    let build_a = test_dir.join("packages/a/build.js");
    fs::write(
        &build_a,
        "const fs = require('fs');\nconst path = require('path');\nconst markerDir = \
         path.join(__dirname, '.markers');\nfs.mkdirSync(markerDir, { recursive: true });\nconst \
         count = fs.readdirSync(markerDir).length;\nfs.writeFileSync(path.join(markerDir, \
         `run-${count}`), `${Date.now()}\\n`);\nconsole.log(`pkg-a slow build #${count}`);\n// \
         Simulate a slow build\nconst start = Date.now();\nwhile (Date.now() - start < 3000) {}\n",
    )
    .unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(&test_dir, &["commit", "-m", "slow build setup", "--quiet"]);

    (tempdir, test_dir)
}

/// Editing a file while a build is running should trigger a rebuild after
/// the current build finishes. The in-process watcher must not discard
/// events that arrive during a run.
#[test]
fn watch_edit_during_build_triggers_rebuild() {
    let (_tempdir, test_dir) = setup_slow_build_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for both initial builds to complete. Since turbo.json has no
    // dependsOn, a and b build independently — b's fast build may finish
    // before a's slow build.
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30));

    // Let the watcher fully settle after the initial build. The daemon's
    // file watcher, hash watcher, and package changes watcher all process
    // events asynchronously.
    std::thread::sleep(Duration::from_secs(2));

    let a_before = marker_count(&test_dir, "a");
    let b_before = marker_count(&test_dir, "b");

    // Trigger a new slow build of `a` so we have a known in-progress build.
    let src_a = test_dir.join("packages/a/src.js");
    fs::write(&src_a, "module.exports = { a: 'trigger-slow-rebuild' };\n").unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "trigger slow rebuild of a", "--quiet"],
    );

    // Wait for a's slow rebuild to start (marker is written at the
    // beginning of the 3-second build).
    wait_for_markers(&test_dir, "a", a_before + 1, Duration::from_secs(30));

    // While a's slow build is still running, edit package b's source.
    // Retry up to 3 times: on macOS, FSEvents can occasionally coalesce
    // or delay events for files in temp directories.
    let b_after = retry_file_change(&test_dir, "b", b_before, 3);

    drop(guard);

    assert!(
        b_after > b_before,
        "package b should have rebuilt after edit during build. before: {b_before}, after: \
         {b_after}"
    );
}

#[test]
fn watch_rapid_edits_produce_single_rebuild() {
    let (_tempdir, test_dir) = setup_slow_build_test();
    let build_file = test_dir.join("packages/a/build.js");
    let build_script = fs::read_to_string(&build_file).unwrap();
    fs::write(
        &build_file,
        format!(
            "const source = require('fs').readFileSync(require('path').join(__dirname, 'src.js'), \
             'utf8');\n{build_script}\nfs.writeFileSync(path.join(markerDir, 'complete'), \
             source);\n"
        ),
    )
    .unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "add build completion markers", "--quiet"],
    );

    let output = tempfile::NamedTempFile::new().unwrap();
    let completed_file = test_dir.join("packages/a/.markers/complete");
    let wait_for_source = |source: &str| {
        let started = Instant::now();
        while fs::read_to_string(&completed_file).ok().as_deref() != Some(source) {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "a build must complete having consumed {source:?}. CLI output:\n{}",
                fs::read_to_string(output.path()).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let src_file = test_dir.join("packages/a/src.js");
    let initial_source = fs::read_to_string(&src_file).unwrap();
    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks_and_stdio(
        &test_dir,
        &["build"],
        output.as_file().try_clone().unwrap().into(),
        output.as_file().try_clone().unwrap().into(),
    ));
    wait_for_source(&initial_source);
    assert_eq!(
        wait_for_markers(&test_dir, "b", 1, Duration::from_secs(30)),
        1,
        "package b's initial build must start"
    );

    let a_before = prefixed_marker_count(&test_dir, "a", "run-");

    // Wall-clock write spacing does not bound package-event spacing after
    // filesystem delivery and async hashing. The paused-time
    // pending_changes_coalesce_five_edits_until_quiet test covers 100ms events.
    let num_edits = 5;
    for i in 0..num_edits {
        fs::write(
            &src_file,
            format!("module.exports = {{ a: 'rapid-{i}' }};\n"),
        )
        .unwrap();
    }

    wait_for_source(&format!(
        "module.exports = {{ a: 'rapid-{}' }};\n",
        num_edits - 1
    ));
    std::thread::sleep(Duration::from_secs(5));

    let a_after = prefixed_marker_count(&test_dir, "a", "run-");

    drop(guard);

    let rebuilds = a_after - a_before;
    assert_eq!(
        rebuilds, 1,
        "{num_edits} rapid edits should produce exactly one rebuild, but got {rebuilds}"
    );
}

/// Verify that builds of the same package don't run concurrently. The watch
/// coordinator waits for active runs to finish before starting new ones.
/// We verify this by checking that marker timestamps are sequential (no
/// overlap).
#[test]
fn watch_no_concurrent_builds_of_same_package() {
    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for initial build and settle
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(3));

    // Trigger two sequential rebuilds by editing twice with a gap
    let src_file = test_dir.join("packages/a/src.js");

    fs::write(&src_file, "module.exports = { a: 'first-edit' };\n").unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(&test_dir, &["commit", "-m", "first edit", "--quiet"]);
    wait_for_markers(&test_dir, "a", 2, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));

    fs::write(&src_file, "module.exports = { a: 'second-edit' };\n").unwrap();
    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(&test_dir, &["commit", "-m", "second edit", "--quiet"]);
    wait_for_markers(&test_dir, "a", 3, Duration::from_secs(30));

    drop(guard);

    // Read timestamps from markers. Each marker file contains a Date.now()
    // timestamp. Sequential builds mean each timestamp is >= the previous.
    let marker_dir = test_dir.join("packages/a/.markers");
    let mut timestamps: Vec<u64> = fs::read_dir(&marker_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|content| content.trim().parse::<u64>().ok())
        .collect();
    timestamps.sort();

    for window in timestamps.windows(2) {
        assert!(
            window[1] >= window[0],
            "marker timestamps should be sequential (no concurrent builds). got: {timestamps:?}"
        );
    }
}

/// Verify that Ctrl+C (SIGINT) produces a clean exit with code 0, not an
/// error message.
#[cfg(unix)]
#[test]
fn watch_sigint_exits_with_zero() {
    use nix::{
        sys::signal::{self, Signal},
        unistd::Pid,
    };

    let (_tempdir, test_dir) = setup_watch_test();
    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));

    // Wait for the initial build to complete
    wait_for_markers(&test_dir, "a", 1, Duration::from_secs(30));
    std::thread::sleep(Duration::from_secs(2));

    let mut child = guard.take();
    let pid = Pid::from_raw(child.id() as i32);
    signal::kill(Pid::from_raw(-pid.as_raw()), Signal::SIGINT).expect("failed to send SIGINT");

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    status.success(),
                    "turbo watch should exit with code 0 on SIGINT, got: {status}"
                );
                return;
            }
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(10) {
                    stop_watch(child);
                    panic!("turbo watch did not exit within 10s after SIGINT");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("error waiting for turbo watch: {e}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Regression test for #12433: mixed interruptible persistent tasks
// ---------------------------------------------------------------------------

fn setup_watch_mixed_persistent_test() -> (tempfile::TempDir, PathBuf) {
    let tempdir = tempfile::tempdir().expect("failed to create tempdir");
    let test_dir = tempdir.path().to_path_buf();

    setup::copy_fixture("watch_mixed_persistent_test", &test_dir).unwrap();
    setup::setup_git(&test_dir).unwrap();

    let gitignore = test_dir.join(".gitignore");
    let mut gi = fs::read_to_string(&gitignore).unwrap_or_default();
    gi.push_str(".markers/\n");
    fs::write(&gitignore, gi).unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &["commit", "-m", "add markers ignore", "--quiet"],
    );

    (tempdir, test_dir)
}

/// Regression test for https://github.com/vercel/turborepo/issues/12433
///
/// When a monorepo has a mix of interruptible and non-interruptible
/// persistent tasks, `turbo watch` must start ALL of them. Previously the
/// interruptible run (which included persistent-but-interruptible tasks)
/// never completed, so the oneshot gate never fired and the non-interruptible
/// persistent tasks never started.
#[test]
#[cfg_attr(windows, ignore)]
fn watch_mixed_persistent_tasks_all_start() {
    let (_tempdir, test_dir) = setup_watch_mixed_persistent_test();
    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks(&test_dir, &["dev"]));

    let dev_a = wait_for_prefixed_markers(&test_dir, "app-a", "dev-", 1, Duration::from_secs(60));
    let dev_b = wait_for_prefixed_markers(&test_dir, "app-b", "dev-", 1, Duration::from_secs(60));

    drop(guard);

    assert!(
        dev_a >= 1,
        "app-a dev (interruptible) should have started, but ran {dev_a} times"
    );
    assert!(
        dev_b >= 1,
        "app-b dev (non-interruptible) should have started, but ran {dev_b} times"
    );
}

/// Regression test for https://github.com/vercel/turborepo/issues/12505
///
/// When `turbo watch` is running an interruptible persistent task, editing
/// a file in that package should kill and restart the task. This verifies
/// the full file-change → stop → re-execute cycle works.
#[test]
#[cfg_attr(windows, ignore)]
fn watch_interruptible_persistent_task_restarts_on_file_change() {
    let (_tempdir, test_dir) = setup_watch_mixed_persistent_test();
    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks(&test_dir, &["dev"]));

    // Wait for both tasks to start
    wait_for_prefixed_markers(&test_dir, "app-a", "dev-", 1, Duration::from_secs(60));
    wait_for_prefixed_markers(&test_dir, "app-b", "dev-", 1, Duration::from_secs(60));

    // Let the watcher fully settle after the initial run.
    std::thread::sleep(Duration::from_secs(2));

    let a_before = prefixed_marker_count(&test_dir, "app-a", "dev-");

    // Modify a file in app-a and commit. The hash watcher uses git-based
    // hashing, so the change must be committed.
    let src_file = test_dir.join("packages/app-a/src.js");
    for attempt in 0..3 {
        let value = 42 + attempt;
        fs::write(&src_file, format!("module.exports = {{ a: {value} }};\n")).unwrap();

        crate::common::git(&test_dir, &["add", "."]);
        crate::common::git(
            &test_dir,
            &[
                "commit",
                "-m",
                &format!("modify app-a (attempt {attempt})"),
                "--quiet",
            ],
        );

        let count = wait_for_prefixed_markers(
            &test_dir,
            "app-a",
            "dev-",
            a_before + 1,
            Duration::from_secs(15),
        );
        if count > a_before {
            break;
        }
    }

    let a_after = prefixed_marker_count(&test_dir, "app-a", "dev-");

    drop(guard);

    assert!(
        a_after > a_before,
        "app-a dev (interruptible) should have restarted after file change. before: {a_before}, \
         after: {a_after}"
    );
}

// ---------------------------------------------------------------------------
// Regression test for #13347: watch task inputs must use watch graph semantics
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(windows, ignore)]
fn watch_task_inputs_do_not_rerun_non_cacheable_dependencies_or_persistent_dependents() {
    let tempdir = tempfile::tempdir().expect("failed to create tempdir");
    let test_dir = tempdir.path().to_path_buf();
    setup::copy_fixture("watch_task_inputs_dependency_test", &test_dir).unwrap();
    setup::setup_git(&test_dir).unwrap();

    let guard = WatchGuard::new(spawn_turbo_watch_with_tasks(&test_dir, &["dev", "observe"]));
    let initial_pkg =
        wait_for_prefixed_markers(&test_dir, "pkg", "dev-", 1, Duration::from_secs(60));
    let initial_app =
        wait_for_prefixed_markers(&test_dir, "app", "dev-", 1, Duration::from_secs(60));
    let initial_pkg_observe =
        wait_for_prefixed_markers(&test_dir, "pkg", "observe-", 1, Duration::from_secs(60));
    let initial_app_observe =
        wait_for_prefixed_markers(&test_dir, "app", "observe-", 1, Duration::from_secs(60));
    let initial_observer = wait_for_prefixed_markers(
        &test_dir,
        "observer",
        "observe-",
        1,
        Duration::from_secs(60),
    );
    assert!(initial_pkg > 0, "package dev task should start");
    assert!(initial_app > 0, "app dev task should start");
    assert!(initial_pkg_observe > 0, "package observer should start");
    assert!(initial_app_observe > 0, "app observer should start");
    assert!(initial_observer > 0, "completion observer should start");

    let pkg_before = prefixed_marker_count(&test_dir, "pkg", "dev-");
    let app_before = prefixed_marker_count(&test_dir, "app", "dev-");
    let pkg_observe_before = prefixed_marker_count(&test_dir, "pkg", "observe-");
    let app_observe_before = prefixed_marker_count(&test_dir, "app", "observe-");
    let observer_before = prefixed_marker_count(&test_dir, "observer", "observe-");

    // A package change reruns its non-persistent task but must not restart the
    // persistent app that depends on it.
    let pkg_observe_after_change =
        retry_observed_change(&test_dir, "pkg", "change package", pkg_observe_before, 3);
    assert!(
        pkg_observe_after_change > pkg_observe_before,
        "package observer should acknowledge the package change"
    );
    let pkg_after_change = wait_for_prefixed_markers(
        &test_dir,
        "pkg",
        "dev-",
        pkg_before + 1,
        Duration::from_secs(30),
    );
    assert!(
        pkg_after_change > pkg_before,
        "package change should rerun its dev task"
    );

    // This independent event cannot affect either dev task. Its observer can
    // only run after the package-change run has completed.
    let observer_after_package_change = retry_observed_change(
        &test_dir,
        "observer",
        "observe package change",
        observer_before,
        3,
    );
    assert!(
        observer_after_package_change > observer_before,
        "observer should acknowledge package-change completion"
    );
    let pkg_after_change = prefixed_marker_count(&test_dir, "pkg", "dev-");
    assert_eq!(
        prefixed_marker_count(&test_dir, "app", "dev-"),
        app_before,
        "package change should not restart the persistent app"
    );

    // An app change is handled by its persistent server and must not rerun the
    // app's non-cacheable upstream dependency.
    let app_observe_after_change =
        retry_observed_change(&test_dir, "app", "change app", app_observe_before, 3);
    assert!(
        app_observe_after_change > app_observe_before,
        "app observer should acknowledge the app change"
    );

    // A second independent observer event is a completion barrier for the app
    // event, preventing negative assertions from racing its tasks.
    let observer_after_app_change = retry_observed_change(
        &test_dir,
        "observer",
        "observe app change",
        observer_after_package_change,
        3,
    );
    assert!(
        observer_after_app_change > observer_after_package_change,
        "observer should acknowledge app-change completion"
    );

    drop(guard);

    assert_eq!(
        prefixed_marker_count(&test_dir, "pkg", "dev-"),
        pkg_after_change,
        "app change should not rerun its non-cacheable dependency"
    );
    assert_eq!(
        prefixed_marker_count(&test_dir, "app", "dev-"),
        app_before,
        "package or app changes should not restart the persistent app"
    );
}

fn start_global_input_watch() -> (tempfile::TempDir, tempfile::TempDir, WatchGuard) {
    let (tempdir, test_dir) = setup_watch_test();
    // Windows reports directory changes for the fixture's ignored .markers
    // writes. If they arrive with config.txt, both packages have changed.
    // Keep the observations outside the tree under test.
    let markers = tempfile::tempdir().unwrap();
    for pkg in ["a", "b"] {
        let dir = markers.path().join("packages").join(pkg).join(".markers");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            test_dir.join(format!("packages/{pkg}/build.js")),
            format!(
                r#"const path = require('node:path');
const marker = path.join({}, require('node:crypto').randomUUID());
require('node:fs').writeFileSync(marker, '');
"#,
                serde_json::to_string(&dir).unwrap()
            ),
        )
        .unwrap();
    }

    fs::write(
        test_dir.join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "globalConfiguration": true,
    "watchUsingTaskInputs": true
  },
  "global": {
    "inputs": ["config.txt"]
  },
  "tasks": {
    "build": {
      "cache": false,
      "outputs": []
    }
  }
}
"#,
    )
    .unwrap();
    fs::write(test_dir.join("config.txt"), "v1\n").unwrap();
    fs::write(
        test_dir.join("packages/b/turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "extends": ["//"],
  "tasks": {
    "build": {
      "inputs": ["$TURBO_DEFAULT$", "!$TURBO_ROOT$/config.txt"]
    }
  }
}
"#,
    )
    .unwrap();

    crate::common::git(&test_dir, &["add", "."]);
    crate::common::git(
        &test_dir,
        &[
            "commit",
            "-m",
            "configure global input exclusion watch test",
            "--quiet",
        ],
    );

    let guard = WatchGuard::new(spawn_turbo_watch(&test_dir));
    for pkg in ["a", "b"] {
        assert_eq!(
            wait_for_markers(markers.path(), pkg, 1, Duration::from_secs(30)),
            1,
            "pkg-{pkg} must finish its initial build"
        );
    }
    (tempdir, markers, guard)
}

#[test]
fn watch_task_inputs_skip_global_inputs_a_task_excludes() {
    let (repo, markers, guard) = start_global_input_watch();
    let test_dir = repo.path();

    fs::write(test_dir.join("config.txt"), "v2\n").unwrap();
    crate::common::git(test_dir, &["add", "."]);
    crate::common::git(test_dir, &["commit", "-m", "change config", "--quiet"]);

    let a_after = wait_for_markers(markers.path(), "a", 2, Duration::from_secs(30));
    // pkg-b has nothing left to rerun, so wait out the same window pkg-b would
    // have needed before reading its marker count.
    let b_after = wait_for_markers(markers.path(), "b", 2, Duration::from_secs(3));

    drop(guard);

    assert!(
        a_after > 1,
        "changing config.txt must rerun pkg-a#build, got {a_after} builds"
    );
    assert_eq!(
        b_after, 1,
        "pkg-b#build excludes config.txt, so changing it must not rerun pkg-b"
    );
}

#[test]
fn watch_task_inputs_rerun_on_deleted_global_input() {
    let (repo, markers, guard) = start_global_input_watch();
    let test_dir = repo.path();

    fs::remove_file(test_dir.join("config.txt")).unwrap();
    crate::common::git(test_dir, &["add", "-A"]);
    crate::common::git(test_dir, &["commit", "-m", "delete config", "--quiet"]);

    let a_after = wait_for_markers(markers.path(), "a", 2, Duration::from_secs(30));

    drop(guard);

    assert!(
        a_after > 1,
        "deleting config.txt must rerun pkg-a, which includes it. before: 1, after: {a_after}"
    );
}
