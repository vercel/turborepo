#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_methods)]

use std::{fs, path::Path};

use crate::common::setup;

const AMBIENT_CARGO_LAYOUT_ENV: &[&str] = &[
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_ARTIFACT_DIR",
    "RUSTC",
    "CARGO_BUILD_RUSTC",
    "HOME",
    "USERPROFILE",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

fn ambient_cargo_layout_env_keys() -> Vec<std::ffi::OsString> {
    let mut keys: Vec<_> = AMBIENT_CARGO_LAYOUT_ENV
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    keys.extend(std::env::vars_os().filter_map(|(name, _)| {
        let name_string = name.to_string_lossy();
        (name_string.starts_with("CARGO_PROFILE_") && name_string.ends_with("_DIR_NAME"))
            .then_some(name)
    }));
    keys
}

fn cargo_ancestors_are_clean(dir: &Path) -> bool {
    dir.ancestors().skip(1).all(|ancestor| {
        ["config.toml", "config"]
            .iter()
            .all(|name| !ancestor.join(".cargo").join(name).exists())
    })
}

fn cargo_tempdir() -> tempfile::TempDir {
    let current = std::env::current_dir().expect("current directory is available");
    let drive_root = current
        .ancestors()
        .last()
        .expect("current directory has a filesystem root");
    if let Ok(tempdir) = tempfile::Builder::new()
        .prefix("turbo-cargo-")
        .tempdir_in(drive_root)
        && cargo_ancestors_are_clean(tempdir.path())
    {
        return tempdir;
    }

    let tempdir = tempfile::tempdir().expect("fallback Cargo fixture root is available");
    assert!(
        cargo_ancestors_are_clean(tempdir.path()),
        "cannot create a Cargo fixture without inherited ancestor config"
    );
    tempdir
}

fn isolated_cargo_environment(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let home = dir.join(".test-home");
    let cargo_home = home.join(".cargo");
    fs::create_dir_all(&cargo_home).unwrap();
    (home, cargo_home)
}

fn active_rustup_toolchain() -> Option<String> {
    let output = std::process::Command::new("rustup")
        .args(["show", "active-toolchain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()?
        .split_whitespace()
        .next()
        .map(str::to_string)
}

fn rustup_home() -> Option<std::path::PathBuf> {
    std::env::var_os("RUSTUP_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".rustup"))
        })
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|home| std::path::Path::new(&home).join(".rustup"))
        })
}

fn cargo_command(dir: &Path) -> std::process::Command {
    let (home, cargo_home) = isolated_cargo_environment(dir);
    let mut command = std::process::Command::new("cargo");
    for name in ambient_cargo_layout_env_keys() {
        command.env_remove(name);
    }
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CARGO_HOME", cargo_home)
        .current_dir(dir);
    if let Some(rustup_home) = rustup_home() {
        command.env("RUSTUP_HOME", rustup_home);
    }
    command
}

fn run_turbo(dir: &Path, args: &[&str]) -> std::process::Output {
    run_turbo_with_env(dir, args, &[])
}

fn run_turbo_with_env(
    dir: &Path,
    args: &[&str],
    environment: &[(&str, &str)],
) -> std::process::Output {
    let (home, cargo_home) = isolated_cargo_environment(dir);
    let config_dir = tempfile::tempdir().expect("failed to create config tempdir");
    let mut command = crate::common::turbo_command(dir);
    for name in ambient_cargo_layout_env_keys() {
        command.env_remove(name);
    }
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CARGO_HOME", &cargo_home)
        .env("TURBO_CONFIG_DIR_PATH", config_dir.path());
    if let Some(rustup_home) = rustup_home() {
        command.env("RUSTUP_HOME", rustup_home);
    }
    for (name, value) in environment {
        command.env(name, value);
    }
    command
        .args(args)
        .output()
        .expect("failed to execute turbo")
}

fn run_turbo_with_shared_cargo_build_dir(dir: &Path, args: &[&str]) -> std::process::Output {
    let build_dir = crate::common::cargo_toolchain_build_dir()
        .to_string_lossy()
        .into_owned();
    run_turbo_with_env(dir, args, &[("CARGO_BUILD_BUILD_DIR", &build_dir)])
}

fn enable_shared_cargo_build_dir(dir: &Path) {
    let turbo_json = dir.join("turbo.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&turbo_json).unwrap()).unwrap();
    config["globalPassThroughEnv"] = serde_json::json!(["CARGO_BUILD_BUILD_DIR"]);
    fs::write(turbo_json, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

fn setup_cargo_monorepo(dir: &Path) {
    setup::setup_integration_test(dir, "cargo_monorepo", "npm@10.5.0", false).unwrap();
}

fn commit_changes(dir: &Path) {
    let gitignore = fs::read_to_string(dir.join(".gitignore")).unwrap_or_default();
    if !gitignore.lines().any(|line| line == ".test-home/") {
        fs::write(
            dir.join(".gitignore"),
            format!("{gitignore}\n.test-home/\n"),
        )
        .unwrap();
    }
    crate::common::git(dir, &["add", "."]);
    crate::common::git(dir, &["commit", "-m", "Test changes", "--quiet"]);
}

fn setup_cargo_pure_workspace(dir: &Path) {
    setup::copy_fixture("cargo_pure_workspace", dir).unwrap();
    setup::setup_git(dir).unwrap();
    assert!(
        !dir.join("package.json").exists(),
        "the pure Cargo fixture must have no package.json"
    );
}

fn setup_cargo_root_package(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        r#"[package]
name = "root-app"
version = "0.1.0"
edition = "2021"

[workspace]
resolver = "2"

[workspace.metadata]
name = "rust-workspace"
"#,
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "experimentalCargoWorkspaces": true,
    "affectedUsingTaskInputs": false
  },
  "tasks": { "build": {} }
}"#,
    )
    .unwrap();
    let output = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&output, "generate root package lockfile");
    setup::setup_git(dir).unwrap();
}

fn setup_patched_cargo_workspace(dir: &Path) {
    for (path, contents) in [
        (
            "Cargo.toml",
            r#"[workspace]
members = ["crates/*"]
resolver = "2"

[workspace.metadata]
name = "acme"

[patch.crates-io]
lib-a = { path = "crates/lib-a" }
"#,
        ),
        (
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = \"0.1.0\"\n",
        ),
        (
            "crates/app/src/main.rs",
            "fn main() {\n    println!(\"{}\", lib_a::greeting());\n}\n",
        ),
        (
            "crates/lib-a/Cargo.toml",
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/lib-a/src/lib.rs",
            "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \
             \"lib-a\",\n]\n\n[[package]]\nname = \"lib-a\"\nversion = \"0.1.0\"\n",
        ),
        (
            "turbo.json",
            r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": { "build": { "dependsOn": ["^build"] } }
}"#,
        ),
        (".gitignore", "target/\n.test-home/\n"),
    ] {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    setup::setup_git(dir).unwrap();
}

#[test]
fn shared_cargo_build_dir_is_concurrency_safe_and_keeps_target_outputs_local() {
    let first = cargo_tempdir();
    let second = cargo_tempdir();
    setup_cargo_monorepo(first.path());
    setup_cargo_monorepo(second.path());
    let build_dir = crate::common::cargo_toolchain_build_dir();
    let first_path = first.path();
    let second_path = second.path();

    let (first_output, second_output) = std::thread::scope(|scope| {
        let first_build = scope.spawn(|| {
            cargo_command(first_path)
                .env("CARGO_BUILD_BUILD_DIR", build_dir)
                .args(["build", "--package=app"])
                .output()
                .unwrap()
        });
        let second_build = scope.spawn(|| {
            cargo_command(second_path)
                .env("CARGO_BUILD_BUILD_DIR", build_dir)
                .args(["build", "--package=app"])
                .output()
                .unwrap()
        });
        (first_build.join().unwrap(), second_build.join().unwrap())
    });
    assert_command_success(&first_output, "first shared-build-dir fixture");
    assert_command_success(&second_output, "second shared-build-dir fixture");

    let first_binary = cargo_binary(first.path(), &["target", "debug"]);
    let second_binary = cargo_binary(second.path(), &["target", "debug"]);
    assert!(
        first_binary.is_file(),
        "first fixture target output missing: {first_binary:?}"
    );
    assert!(
        second_binary.is_file(),
        "second fixture target output missing: {second_binary:?}"
    );
    assert_ne!(first_binary, second_binary);
    assert!(
        build_dir.join("debug").is_dir(),
        "Cargo compiler artifacts should use the shared build directory"
    );

    let output = cargo_command(first.path())
        .env("CARGO_BUILD_BUILD_DIR", build_dir)
        .env("CARGO_TERM_COLOR", "never")
        .args(["build", "--package=app", "--verbose"])
        .output()
        .unwrap();
    assert_command_success(&output, "warm shared-build-dir fixture");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("Fresh app"),
        "a repeated build in the same workspace should reuse Cargo compilation artifacts: \
         {combined}"
    );
    assert!(
        cargo_binary(first.path(), &["target", "debug"]).is_file(),
        "the warm build should still emit under the fixture's local target"
    );
}

fn cargo_binary(dir: &Path, segments: &[&str]) -> std::path::PathBuf {
    let mut path = dir.to_path_buf();
    path.extend(segments);
    path.push(if cfg!(windows) { "app.exe" } else { "app" });
    path
}

fn create_directory_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();

    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("failed to create Cargo test junction");
        assert!(
            status.success(),
            "failed to create test junction {link:?} -> {target:?}"
        );
    }
}

fn assert_command_success(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn configure_build_without_outputs(dir: &Path) {
    fs::write(
        dir.join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": { "build": { "dependsOn": ["^build"] } }
}"#,
    )
    .unwrap();
}

#[test]
fn test_cargo_packages_in_task_graph() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let output = run_turbo(tempdir.path(), &["build", "--dry-run=json"]);
    assert!(output.status.success(), "dry-run failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("dry-run emits JSON");

    let tasks = json["tasks"].as_array().expect("tasks array");
    let task =
        |id: &str| -> Option<&serde_json::Value> { tasks.iter().find(|t| t["taskId"] == id) };

    let app_build = task("app#build").expect("app#build in graph");
    assert_eq!(app_build["command"], "cargo build --package=app --locked");
    let app_directory = Path::new("crates").join("app");
    assert_eq!(
        app_build["directory"].as_str().map(Path::new),
        Some(app_directory.as_path())
    );
    let app_log = turborepo_types::TaskLogSpec::new(
        "app",
        turbopath::AnchoredSystemPath::new("crates/app").unwrap(),
        "build",
        None,
    )
    .disk_path()
    .to_string();
    assert_eq!(
        app_build["logFile"].as_str().map(Path::new),
        Some(Path::new(&app_log))
    );
    assert!(task("lib-a#build").is_some());
    assert!(
        app_build["dependencies"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("lib-a#build"))
    );
    let js_build = task("js-pkg#build").expect("js-pkg#build in graph");
    assert!(
        js_build["command"]
            .as_str()
            .is_some_and(|c| c.contains("echo")),
        "js task keeps its script command, got {js_build:?}"
    );

    let inputs: Vec<&str> = app_build["resolvedTaskDefinition"]["inputs"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    assert!(
        inputs.iter().any(|i| i.contains("crates/lib-a")),
        "dependency crate sources must be inputs, got {inputs:?}"
    );
    let outputs: Vec<&str> = app_build["resolvedTaskDefinition"]["outputs"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let output_name = if cfg!(windows) { "app.exe" } else { "app" };
    let cargo_outputs: Vec<_> = outputs
        .iter()
        .filter(|output| output.contains("/target/"))
        .copied()
        .collect();
    let expected_output = format!("../../target/debug/{output_name}");
    assert_eq!(cargo_outputs, [expected_output.as_str()]);
    assert!(cargo_outputs.iter().all(|output| !output.contains('*')));
}

#[test]
fn test_affected_selects_root_cargo_package_after_source_edit() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_root_package(dir);

    fs::write(
        dir.join("src/main.rs"),
        "fn main() { println!(\"changed\"); }\n",
    )
    .unwrap();

    let output = run_turbo_with_env(
        dir,
        &["run", "build", "--affected", "--dry=json"],
        &[("TURBO_SCM_BASE", "HEAD")],
    );
    assert_command_success(&output, "root package affected dry run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let task_ids: Vec<_> = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|task| task["taskId"].as_str())
        .collect();
    assert!(
        task_ids.contains(&"root-app#build"),
        "a source-only edit to a root Cargo package must select its tasks: {task_ids:?}"
    );
}

#[test]
fn test_cargo_root_package_can_be_filtered_and_built() {
    let tempdir = cargo_tempdir();
    setup_cargo_root_package(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=root-app", "--dry-run=json"],
    );
    assert_command_success(&output, "root package dry run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packages"], serde_json::json!(["root-app"]));
    let task = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "root-app#build"))
        .expect("root-app#build in graph");
    assert_eq!(task["command"], "cargo build --package=root-app --locked");

    let output = run_turbo(tempdir.path(), &["run", "build", "--filter=root-app"]);
    assert_command_success(&output, "root package build");
    let binary = tempdir
        .path()
        .join("target")
        .join("debug")
        .join(if cfg!(windows) {
            "root-app.exe"
        } else {
            "root-app"
        });
    assert!(
        binary.exists(),
        "root package binary must exist at {binary:?}"
    );

    let output = run_turbo(tempdir.path(), &["prune", "root-app"]);
    assert!(
        !output.status.success(),
        "root package prune must fail closed"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has no directory of its own"),
        "root package prune must explain the limitation: {output:?}"
    );
}

#[test]
fn test_cargo_library_build_can_be_filtered() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    configure_build_without_outputs(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=lib-a", "--dry-run=json"],
    );
    assert!(output.status.success(), "dry run failed: {output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Cargo library artifacts have no stable outputs for Turborepo to restore"),
        "library build must explain why caching is disabled: {output:?}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let task = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "lib-a#build"))
        .expect("lib-a#build in graph");
    assert_eq!(task["command"], "cargo build --package=lib-a --locked");
    assert_eq!(task["resolvedTaskDefinition"]["cache"], false);

    let output = run_turbo(tempdir.path(), &["run", "lib-a#build", "--dry-run=json"]);
    assert!(output.status.success(), "package task failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["tasks"].as_array().is_some_and(|tasks| {
        tasks.iter().any(|task| {
            task["taskId"] == "lib-a#build"
                && task["command"] == "cargo build --package=lib-a --locked"
        })
    }));

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=lib-a",
            "--force",
            "--log-order=grouped",
        ],
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "filtered build failed: {combined}");
    assert!(
        combined.contains("lib-a:build"),
        "expected the library build task to execute: {combined}"
    );
    assert!(!combined.contains("No tasks were executed"));
}

#[test]
fn test_unfiltered_cargo_build_falls_back_to_libraries() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::remove_dir_all(tempdir.path().join("crates/app")).unwrap();
    let status = cargo_command(tempdir.path())
        .arg("generate-lockfile")
        .status()
        .unwrap();
    assert!(status.success());

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry-run=json"]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = json["tasks"].as_array().unwrap();
    let command = |task_id: &str| {
        tasks
            .iter()
            .find(|task| task["taskId"] == task_id)
            .and_then(|task| task["command"].as_str())
    };
    assert_eq!(
        command("lib-a#build"),
        Some("cargo build --package=lib-a --locked")
    );
    assert_eq!(
        command("lib-a-test-util#build"),
        Some("cargo build --package=lib-a-test-util --locked")
    );
}

#[test]
fn test_rustup_selection_reaches_strict_and_loose_execution() {
    let toolchain = active_rustup_toolchain().expect("test toolchain is managed by rustup");
    let rustup_home = rustup_home().expect("rustup home is available");
    let rustup_home = rustup_home.to_string_lossy().into_owned();
    let toolchain_literal = serde_json::to_string(&toolchain).unwrap();
    let home_literal = serde_json::to_string(&rustup_home).unwrap();

    for env_mode in ["strict", "loose"] {
        let tempdir = cargo_tempdir();
        setup_cargo_monorepo(tempdir.path());
        let manifest = tempdir.path().join("crates/app/Cargo.toml");
        let contents = fs::read_to_string(&manifest).unwrap();
        fs::write(
            manifest,
            contents.replacen("[package]", "[package]\nbuild = \"build.rs\"", 1),
        )
        .unwrap();
        fs::write(
            tempdir.path().join("crates/app/build.rs"),
            format!(
                "fn main() {{\n    assert_eq!(std::env::var(\"RUSTUP_TOOLCHAIN\").unwrap(), \
                 {toolchain_literal});\n    assert_eq!(std::env::var(\"RUSTUP_HOME\").unwrap(), \
                 {home_literal});\n}}\n"
            ),
        )
        .unwrap();
        let environment = [
            ("RUSTUP_TOOLCHAIN", toolchain.as_str()),
            ("RUSTUP_HOME", rustup_home.as_str()),
        ];
        let output = run_turbo_with_env(
            tempdir.path(),
            &["build", "--filter=app", "--env-mode", env_mode],
            &environment,
        );
        assert!(
            output.status.success(),
            "{env_mode} build failed: {output:?}"
        );
    }
}

#[test]
fn test_cargo_build_executes_caches_and_restores() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=app", "--log-order", "grouped"],
    );
    assert!(output.status.success(), "cold build failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cache miss"), "expected miss: {stdout}");
    let bin = tempdir
        .path()
        .join("target")
        .join("debug")
        .join(if cfg!(windows) { "app.exe" } else { "app" });
    assert!(bin.exists(), "cargo build must produce the binary");

    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("app:build: cache hit"),
        "second app build should be cached: {stdout}"
    );

    fs::remove_file(&bin).unwrap();
    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("app:build: cache hit"),
        "restored app build should be cached: {stdout}"
    );
    assert!(bin.exists(), "deliverable must be restored from cache");
}

#[test]
fn test_cargo_build_output_policy_wires_args_config_and_env() {
    let fixture = cargo_tempdir();
    let repo = fixture.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    setup_cargo_monorepo(&repo);
    configure_build_without_outputs(&repo);
    enable_shared_cargo_build_dir(&repo);

    let app_build = |args: &[&str], env: &[(&str, &str)]| {
        let output = run_turbo_with_env(&repo, args, env);
        assert_command_success(&output, "app build dry run");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["tasks"]
            .as_array()
            .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#build"))
            .cloned()
            .expect("app#build task")
    };

    let exe = std::env::consts::EXE_SUFFIX;
    let debug = app_build(&["build", "--filter=app", "--dry-run=json"], &[]);
    assert_eq!(debug["resolvedTaskDefinition"]["cache"], true);
    assert_eq!(
        debug["resolvedTaskDefinition"]["outputs"],
        serde_json::json!([format!("../../target/debug/app{exe}")])
    );

    let release = app_build(
        &["build", "--filter=app", "--dry-run=json", "--", "--release"],
        &[],
    );
    assert_ne!(
        release["hash"], debug["hash"],
        "release profile must isolate its task hash from debug"
    );
    assert_eq!(
        release["resolvedTaskDefinition"]["outputs"],
        serde_json::json!([format!("../../target/release/app{exe}")])
    );

    let target_override = app_build(
        &[
            "build",
            "--filter=app",
            "--dry-run=json",
            "--",
            "--release",
            "--target=x86_64-pc-windows-msvc",
        ],
        &[("CARGO_BUILD_TARGET", "aarch64-apple-darwin")],
    );
    assert_ne!(
        target_override["hash"], release["hash"],
        "CLI --target must isolate its task hash from host release"
    );
    assert_eq!(
        target_override["resolvedTaskDefinition"]["outputs"],
        serde_json::json!(["../../target/x86_64-pc-windows-msvc/release/app.exe"])
    );

    let shared_build_dir = crate::common::cargo_toolchain_build_dir()
        .to_string_lossy()
        .into_owned();
    let shared = app_build(
        &["build", "--filter=app", "--dry-run=json"],
        &[("CARGO_BUILD_BUILD_DIR", &shared_build_dir)],
    );
    assert_ne!(
        shared["hash"], debug["hash"],
        "CARGO_BUILD_BUILD_DIR must change the task hash"
    );
    assert_eq!(
        shared["resolvedTaskDefinition"]["outputs"], debug["resolvedTaskDefinition"]["outputs"],
        "CARGO_BUILD_BUILD_DIR must not relocate Cargo target outputs"
    );

    let cargo_config = repo.join(".cargo");
    fs::create_dir_all(&cargo_config).unwrap();
    fs::write(
        cargo_config.join("config.toml"),
        "[build]\ntarget-dir = \"configured-target\"\n",
    )
    .unwrap();
    let configured = app_build(&["build", "--filter=app", "--dry-run=json"], &[]);
    assert_ne!(
        configured["hash"], debug["hash"],
        "repository .cargo/config.toml target-dir must change the task hash"
    );
    assert_eq!(
        configured["resolvedTaskDefinition"]["outputs"],
        serde_json::json!([format!("../../configured-target/debug/app{exe}")])
    );
    fs::remove_dir_all(&cargo_config).unwrap();

    let outside = fixture.path().join("outside-target");
    fs::create_dir_all(&outside).unwrap();
    create_directory_link(&outside, &repo.join("escape"));
    let escaping = app_build(
        &["build", "--filter=app", "--dry-run=json"],
        &[("CARGO_TARGET_DIR", "escape/build")],
    );
    assert_eq!(
        escaping["resolvedTaskDefinition"]["cache"], false,
        "escaping symlink target directory must disable caching"
    );
}

#[test]
fn test_cargo_command_override_preserves_native_task_contract() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "experimentalCargoWorkspaces": true,
    "experimentalTaskCommand": true
  },
  "tasks": {
    "app#build": {
      "command": [
        "node",
        "-e",
        "require('fs').writeFileSync('custom-output.txt', process.env.OVERRIDE_ENV)"
      ],
      "inputs": ["$TURBO_DEFAULT$", "custom-input.txt"],
      "outputs": ["custom-output.txt"],
      "env": ["OVERRIDE_ENV"]
    }
  }
}"#,
    )
    .unwrap();
    fs::write(tempdir.path().join("crates/app/custom-input.txt"), "input").unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=app", "--dry-run=json"],
    );
    assert!(output.status.success(), "dry-run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let build = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#build"))
        .expect("app#build in graph");
    let definition = &build["resolvedTaskDefinition"];
    let inputs = definition["inputs"].as_array().expect("resolved inputs");
    assert!(
        inputs.iter().any(|input| input == "../../Cargo.toml"),
        "override should preserve the native Cargo workspace inputs: {inputs:?}"
    );
    assert!(
        inputs.iter().any(|input| input == "../../crates/lib-a/**"),
        "override should preserve native dependency inputs: {inputs:?}"
    );
    assert!(
        inputs.iter().any(|input| input == "custom-input.txt"),
        "override should append explicitly configured inputs: {inputs:?}"
    );
    let outputs = definition["outputs"].as_array().expect("resolved outputs");
    assert!(
        outputs.iter().any(|output| output == "custom-output.txt"),
        "override should preserve explicitly configured outputs: {outputs:?}"
    );
    let output_name = if cfg!(windows) { "app.exe" } else { "app" };
    let cargo_output = format!("../../target/debug/{output_name}");
    assert!(
        outputs.iter().any(|output| output == &cargo_output),
        "override should preserve native Cargo outputs: {outputs:?}"
    );
    let env = definition["env"].as_array().expect("resolved environment");
    assert!(env.iter().any(|value| value == "OVERRIDE_ENV"));
    assert!(
        env.iter().any(|value| value == "RUSTFLAGS"),
        "override should preserve native Cargo hash environment: {env:?}"
    );
    assert_eq!(definition["cache"], true);

    let bin = tempdir
        .path()
        .join("target")
        .join("debug")
        .join(if cfg!(windows) { "app.exe" } else { "app" });
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, "stale cargo deliverable").unwrap();

    let run = || {
        run_turbo_with_env(
            tempdir.path(),
            &["run", "build", "--filter=app", "--log-order", "grouped"],
            &[("OVERRIDE_ENV", "configured")],
        )
    };
    let output = run();
    assert!(output.status.success(), "override failed: {output:?}");
    let custom_output = tempdir.path().join("crates/app/custom-output.txt");
    assert_eq!(fs::read_to_string(&custom_output).unwrap(), "configured");

    fs::remove_file(&bin).unwrap();
    fs::remove_file(&custom_output).unwrap();
    let output = run();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "cache restore failed: {output:?}");
    assert!(
        stdout.contains("FULL TURBO"),
        "expected cache hit: {stdout}"
    );
    assert!(custom_output.exists(), "configured output must be restored");
    assert!(bin.exists(), "native Cargo output must be restored");
}

#[test]
fn test_cargo_run_and_dev_default_to_uncached() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    enable_shared_cargo_build_dir(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["run", "run", "--filter=app", "--dry-run=json"],
    );
    assert!(output.status.success(), "run dry-run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let run = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#run"))
        .expect("app#run in graph");
    assert_eq!(run["resolvedTaskDefinition"]["cache"], false);

    let output = run_turbo(
        tempdir.path(),
        &["run", "dev", "--filter=app", "--dry-run=json"],
    );
    assert!(output.status.success(), "dev dry-run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let dev = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#dev"))
        .expect("app#dev in graph");
    assert_eq!(dev["resolvedTaskDefinition"]["cache"], false);

    for _ in 0..2 {
        let output = run_turbo_with_shared_cargo_build_dir(
            tempdir.path(),
            &["run", "run", "--filter=app", "--log-order", "grouped"],
        );
        assert!(output.status.success(), "cargo run failed: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("cache bypass"),
            "cargo run must execute every time: {stdout}"
        );
        assert!(
            stdout.contains("hello from lib-a"),
            "cargo run must start the requested process: {stdout}"
        );
    }
    let app_binary = cargo_binary(tempdir.path(), &["target", "debug"]);
    assert!(
        app_binary.is_file(),
        "cargo run must keep its executable under the fixture target: {app_binary:?}"
    );
}

#[test]
fn test_command_override_preserves_native_cache_defaults() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": {
    "experimentalCargoWorkspaces": true,
    "experimentalTaskCommand": true
  },
  "tasks": {
    "app#run": { "command": ["node", "-e", "console.log('cargo')"] },
    "js-pkg#run": { "command": ["node", "-e", "console.log('js')"] },
    "app#dev": {
      "command": ["node", "-e", "console.log('explicit')"],
      "cache": false
    }
  }
}"#,
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "run",
            "--filter=app",
            "--filter=js-pkg",
            "--dry-run=json",
        ],
    );
    assert!(output.status.success(), "run dry-run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let tasks = json["tasks"].as_array().expect("tasks array");
    let cargo_run = tasks
        .iter()
        .find(|task| task["taskId"] == "app#run")
        .expect("app#run in graph");
    assert_eq!(
        cargo_run["resolvedTaskDefinition"]["cache"], false,
        "the command override should preserve Cargo's uncached run default"
    );
    let js_run = tasks
        .iter()
        .find(|task| task["taskId"] == "js-pkg#run")
        .expect("js-pkg#run in graph");
    assert_eq!(
        js_run["resolvedTaskDefinition"]["cache"], true,
        "the command override should preserve JavaScript's cache default"
    );

    let output = run_turbo(
        tempdir.path(),
        &["run", "dev", "--filter=app", "--dry-run=json"],
    );
    assert!(output.status.success(), "dev dry-run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let dev = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#dev"))
        .expect("app#dev in graph");
    assert_eq!(
        dev["resolvedTaskDefinition"]["cache"], false,
        "explicit cache configuration must win"
    );

    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {
    "run": { "cache": true },
    "build": { "cache": false }
  }
}"#,
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "run", "build", "--filter=app", "--dry-run=json"],
    );
    assert!(
        output.status.success(),
        "native cache override dry-run failed: {output:?}"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let tasks = json["tasks"].as_array().expect("tasks array");
    let native_run = tasks
        .iter()
        .find(|task| task["taskId"] == "app#run")
        .expect("app#run in graph");
    assert_eq!(native_run["command"], "cargo run --package=app --locked");
    assert_eq!(native_run["resolvedTaskDefinition"]["cache"], true);
    let native_build = tasks
        .iter()
        .find(|task| task["taskId"] == "app#build")
        .expect("app#build in graph");
    assert_eq!(
        native_build["command"],
        "cargo build --package=app --locked"
    );
    assert_eq!(native_build["resolvedTaskDefinition"]["cache"], false);
}

#[test]
fn test_dependency_crate_change_invalidates_entrypoint() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let output = run_turbo(tempdir.path(), &["build", "--filter=app"]);
    assert!(output.status.success(), "cold build failed: {output:?}");

    let lib = tempdir.path().join("crates/lib-a/src/lib.rs");
    fs::write(
        &lib,
        "pub fn greeting() -> &'static str {\n    \"changed\"\n}\n",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("cache miss"),
        "dependency source change must invalidate the entrypoint: {stdout}"
    );
}

#[test]
fn test_patched_dependency_crate_change_invalidates_entrypoint() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_patched_cargo_workspace(dir);

    let output = run_turbo(dir, &["run", "build", "--filter=app", "--dry=json"]);
    assert_command_success(&output, "patched workspace dry run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let app_build = |json: &serde_json::Value| {
        json["tasks"]
            .as_array()
            .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#build"))
            .cloned()
            .expect("app#build task")
    };
    let baseline = app_build(&json);
    assert_eq!(
        baseline["resolvedTaskDefinition"]["cache"], true,
        "a resolved workspace keeps automatic caching: {json}"
    );
    assert!(
        json["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(|task| task["taskId"] == "lib-a#build")),
        "the patched library must be a dependency of app#build: {json}"
    );

    let output = run_turbo(
        dir,
        &["run", "build", "--filter=app", "--log-order", "grouped"],
    );
    assert_command_success(&output, "cold patched build");

    fs::write(
        dir.join("crates/lib-a/src/lib.rs"),
        "pub fn greeting() -> &'static str {\n    \"changed\"\n}\n",
    )
    .unwrap();
    let output = run_turbo(
        dir,
        &["run", "build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("cache miss"),
        "editing the patched dependency must invalidate the consumer: {stdout}"
    );
}

#[test]
fn test_dependency_crate_node_modules_does_not_change_entrypoint_hash() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    let app_build_hash = || {
        let output = run_turbo(tempdir.path(), &["build", "--filter=app", "--dry-run=json"]);
        assert_command_success(&output, "app build dry run");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["tasks"]
            .as_array()
            .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#build"))
            .map(|task| task["hash"].as_str().unwrap().to_string())
            .expect("app#build task")
    };
    let lib = tempdir.path().join("crates/lib-a");
    let baseline = app_build_hash();

    let installed = lib.join("node_modules/pkg/index.js");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, "module.exports = 1;\n").unwrap();
    assert_eq!(
        app_build_hash(),
        baseline,
        "node_modules in a dependency crate must not change the entrypoint hash"
    );

    fs::write(
        lib.join("src/lib.rs"),
        "pub fn greeting() -> &'static str {\n    \"changed\"\n}\n",
    )
    .unwrap();
    assert_ne!(
        app_build_hash(),
        baseline,
        "a source edit in a dependency crate must change the entrypoint hash"
    );
}

#[test]
fn test_cargo_explicit_node_modules_inputs_respect_exclusions_and_defaults() {
    for input in [
        "node_modules/pkg/index.js",
        "node_modules/pkg/*.js",
        "node_modules/pkg",
    ] {
        for excluded in [false, true] {
            let tempdir = cargo_tempdir();
            setup_cargo_monorepo(tempdir.path());
            let turbo_json = tempdir.path().join("turbo.json");
            let mut config: serde_json::Value =
                serde_json::from_slice(&fs::read(&turbo_json).unwrap()).unwrap();
            let mut inputs = vec![
                "$TURBO_DEFAULT$".to_string(),
                format!("$TURBO_ROOT$/crates/lib-a/{input}"),
            ];
            if excluded {
                inputs.push("!$TURBO_ROOT$/crates/lib-a/node_modules/pkg/index.js".to_string());
            }
            config["tasks"]["app#build"] = serde_json::json!({
                "dependsOn": [],
                "inputs": inputs
            });
            fs::write(turbo_json, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

            let app = tempdir.path().join("crates/app");
            let dependency = tempdir.path().join("crates/lib-a");
            let named = dependency.join("node_modules/pkg/index.js");
            let sibling = dependency.join("node_modules/other/index.js");
            for file in [&named, &sibling] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "module.exports = 1;\n").unwrap();
            }
            let app_build_hash = || {
                let output =
                    run_turbo(tempdir.path(), &["build", "--filter=app", "--dry-run=json"]);
                assert_command_success(&output, "app build dry run");
                let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                let task = json["tasks"]
                    .as_array()
                    .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "app#build"))
                    .expect("app#build task");
                assert_eq!(task["dependencies"], serde_json::json!([]));
                task["hash"].as_str().unwrap().to_string()
            };
            let baseline = app_build_hash();

            fs::write(&named, "module.exports = 2;\n").unwrap();
            let after_named = app_build_hash();
            if excluded {
                assert_eq!(
                    after_named, baseline,
                    "an explicit exclusion must override {input} and default inputs"
                );
            } else {
                assert_ne!(
                    after_named, baseline,
                    "explicit input {input} must hash the named node_modules file"
                );
            }

            fs::write(&sibling, "module.exports = 2;\n").unwrap();
            let after_sibling = app_build_hash();
            assert_eq!(
                after_sibling, after_named,
                "an ignored sibling must not affect {input}, excluded={excluded}"
            );

            fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
            assert_ne!(
                app_build_hash(),
                after_sibling,
                "default source inputs must still be hashed for {input}, excluded={excluded}"
            );
        }
    }
}

#[test]
fn test_prune_produces_buildable_cargo_workspace() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let status = cargo_command(tempdir.path())
        .arg("generate-lockfile")
        .status()
        .expect("cargo generate-lockfile runs");
    assert!(status.success());

    let output = run_turbo(tempdir.path(), &["prune", "app"]);
    assert!(output.status.success(), "prune failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Added app"), "{stdout}");
    assert!(stdout.contains("Added lib-a"), "{stdout}");

    let out = tempdir.path().join("out");
    assert!(out.join("crates/app/src/main.rs").exists());
    assert!(out.join("crates/lib-a/src/lib.rs").exists());
    assert!(out.join("crates/lib-a-test-util/src/lib.rs").exists());
    assert!(out.join("Cargo.toml").exists());
    assert!(out.join("Cargo.lock").exists());
    assert!(!out.join("packages/js-pkg").exists());

    let manifest = fs::read_to_string(out.join("Cargo.toml")).unwrap();
    assert!(
        manifest.contains(r#"members = ["crates/app", "crates/lib-a", "crates/lib-a-test-util"]"#),
        "explicit members expected, got: {manifest}"
    );

    let build = cargo_command(&out)
        .args(["build", "--locked", "-p", "app"])
        .output()
        .expect("cargo build runs");
    assert!(
        build.status.success(),
        "pruned workspace must build --locked: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = std::process::Command::new(cargo_binary(&out, &["target", "debug"]))
        .output()
        .expect("pruned binary runs");
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("hello from lib-a"),
        "pruned binary output: {run:?}"
    );
}

#[test]
fn test_prune_task_aware_cross_toolchain_buildable_output() {
    use serde_json::json;

    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_monorepo(dir);
    let config = json!({
        "futureFlags": {
            "experimentalCargoWorkspaces": true,
            "affectedUsingTaskInputs": true
        },
        "tasks": {
            "build": {"dependsOn": ["^build"]},
            "js-pkg#build": {"dependsOn": ["app#build"]},
            "app#build": {"dependsOn": ["^build", "js-pkg#prepare"]},
            "prepare": {}
        }
    });
    fs::write(dir.join("turbo.json"), config.to_string()).unwrap();
    fs::write(
        dir.join("packages/js-pkg/package.json"),
        json!({
            "name": "js-pkg", "version": "1.0.0",
            "scripts": {"build": "echo js-pkg built", "prepare": "echo js-pkg prepared"}
        })
        .to_string(),
    )
    .unwrap();

    // Deleting a pruned output immediately after building it can fail on
    // Windows while handles are released; the tempdir is cleaned up on drop
    // instead.
    let outputs = cargo_tempdir();

    for scope in ["js-pkg", "app"] {
        let out = outputs.path().join(scope);
        let out_dir = out.to_str().expect("tempdir path is UTF-8");
        let output = run_turbo(dir, &["prune", scope, "--out-dir", out_dir]);
        assert_command_success(&output, "task-aware cross-toolchain prune");
        assert!(out.join("crates/app/src/main.rs").exists());
        assert!(out.join("packages/js-pkg/package.json").exists());
        assert!(out.join("crates/lib-a/src/lib.rs").exists());
        assert!(out.join("crates/lib-a-test-util/src/lib.rs").exists());

        let cargo_build = cargo_command(&out)
            .args(["build", "--locked", "-p", "app"])
            .output()
            .expect("cargo build runs");
        assert_command_success(&cargo_build, "task-aware pruned cargo build --locked");
        // Resolve npm.cmd through PATHEXT on Windows.
        let npm = which::which("npm").expect("npm is available on PATH");
        let install = std::process::Command::new(npm)
            .args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
            .current_dir(&out)
            .output()
            .expect("npm ci runs");
        assert_command_success(&install, "task-aware pruned npm ci");
        let js_build = run_turbo(&out, &["run", "build", "--filter=js-pkg"]);
        assert_command_success(&js_build, "task-aware pruned cross-toolchain build");
    }
}

#[test]
fn test_filter_hint_when_cargo_disabled() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let cases: [(&str, &str, &[&str]); 3] = [
        (
            "plain filter",
            r#"{ "tasks": { "build": { "dependsOn": ["^build"] } } }"#,
            &["build", "--filter=app"],
        ),
        (
            "tag filter",
            r#"{ "tasks": { "build": { "dependsOn": ["^build"] } } }"#,
            &["build", "--filter=tag:ci", "--filter=app", "--dry=json"],
        ),
        (
            "task filter",
            r#"{
                "futureFlags": { "filterUsingTasks": true },
                "tasks": { "build": { "dependsOn": ["^build"] } }
            }"#,
            &["build", "--filter=tag:ci", "--filter=app", "--dry=json"],
        ),
    ];

    for (label, turbo_json, args) in cases {
        fs::write(tempdir.path().join("turbo.json"), turbo_json).unwrap();

        let output = run_turbo(tempdir.path(), args);
        assert!(!output.status.success(), "{label} miss must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("No package found with name 'app'"),
            "{label}: expected filter miss: {stderr}"
        );
        assert!(
            stderr.contains("experimentalCargoWorkspaces"),
            "{label}: expected the opt-in hint: {stderr}"
        );
    }
}

#[test]
fn test_command_override_on_cargo_packages() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
            "futureFlags": {
                "experimentalCargoWorkspaces": true,
                "experimentalTaskCommand": true
            },
            "tasks": {
                "greet": { "command": { "rust": ["echo", "hello-from-rust-map"] } },
                "acme#test": { "command": ["echo", "replaced-cargo-test"] }
            }
        }"#,
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["run", "greet", "--filter=lib-a"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "greet failed: {combined}");
    assert!(
        combined.contains("hello-from-rust-map"),
        "map default should apply to crates: {combined}"
    );

    let output = run_turbo(tempdir.path(), &["run", "test", "--filter=acme"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "test failed: {combined}");
    assert!(
        combined.contains("replaced-cargo-test"),
        "override should replace the verb table: {combined}"
    );
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
#[test]
#[ignore = "downloads the pinned sccache release into an isolated store"]
fn cargo_reuses_compiler_entries_and_refreshes_only_for_new_results() {
    for incremental in ["0", "1"] {
        check_compiler_reuse(incremental);
    }
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn check_compiler_reuse(incremental: &str) {
    let first = cargo_tempdir();
    let second = cargo_tempdir();
    let store = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    for dir in [first.path(), second.path()] {
        setup_cargo_pure_workspace(dir);
        configure_build_without_outputs(dir);
        let dep = dir.join("crates/location");
        fs::create_dir_all(dep.join("src")).unwrap();
        fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname='location'\nversion='0.1.0'\nedition='2021'\n",
        )
        .unwrap();
        fs::write(
            dep.join("src/lib.rs"),
            r#"pub const PATH: &str = env!("CARGO_MANIFEST_DIR");"#,
        )
        .unwrap();
        let app = dir.join("crates/app/Cargo.toml");
        let manifest = fs::read_to_string(&app).unwrap();
        fs::write(
            app,
            format!("{manifest}\nlocation = {{ path = '../location' }}\n"),
        )
        .unwrap();
        assert_command_success(
            &cargo_command(dir)
                .args(["generate-lockfile", "--offline"])
                .output()
                .unwrap(),
            "generate lockfile",
        );
    }
    let build = |dir: &Path| {
        // Match Cargo's working directory spelling for the checkout-local
        // CARGO_HOME, including on macOS where /var aliases /private/var.
        let dir = dir.canonicalize().unwrap();
        let output = run_turbo_with_env(
            &dir,
            &[
                "run",
                "app#build",
                "--only",
                "--cache=local:rw",
                "--cache-dir",
                cache.path().to_str().unwrap(),
                "-vv",
            ],
            &[
                ("TURBO_TOOL_STORE", store.path().to_str().unwrap()),
                ("CI", "true"),
                ("CARGO_INCREMENTAL", incremental),
                ("CARGO_NET_OFFLINE", "false"),
            ],
        );
        assert_command_success(&output, "app build");
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let cold = build(first.path());
    assert!(cold.contains("saving compiler cache"), "{cold}");
    let dir = second.path();
    fs::write(
        dir.join("crates/app/src/main.rs"),
        r#"fn main() { println!("edited {} {}", lib_a::greeting(), location::PATH); }"#,
    )
    .unwrap();
    let warm = build(dir);
    assert!(
        warm.contains("app:build: cache miss") && warm.contains("restored compiler cache"),
        "{warm}"
    );
    assert!(warm.contains("sccache cache hits: 1"), "{warm}");
    assert!(warm.contains("saving compiler cache"), "{warm}");
    let binary = cargo_binary(dir, &["target", "debug"]);
    let result = std::process::Command::new(&binary).output().unwrap();
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        format!(
            "edited hello from lib-a {}",
            dir.join("crates/location")
                .canonicalize()
                .unwrap()
                .display()
        )
    );
    fs::remove_dir_all(dir.join("target")).unwrap();
    fs::write(
        dir.join("crates/app/src/main.rs"),
        r#"fn main() { println!("again {} {}", lib_a::greeting(), location::PATH); }"#,
    )
    .unwrap();
    let reused = build(dir);
    assert!(reused.contains("app:build: cache miss"), "{reused}");
    assert!(reused.contains("sccache cache hits: 2"), "{reused}");
    assert!(!reused.contains("saving compiler cache"), "{reused}");
    fs::remove_dir_all(dir.join("target")).unwrap();
    let hit = build(dir);
    assert!(hit.contains("app:build: cache hit"), "{hit}");
    assert!(!hit.contains("restored compiler cache"));
    assert!(binary.is_file());
    assert!(!dir.join("target/debug/deps").exists());
}

#[test]
fn test_cargo_workspace_single_package_flag_preserves_execution_shape() {
    for with_root_package_json in [false, true] {
        let tempdir = cargo_tempdir();
        setup_cargo_pure_workspace(tempdir.path());
        if with_root_package_json {
            fs::write(
                tempdir.path().join("package.json"),
                r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","scripts":{"build":"echo root"}}"#,
            )
            .unwrap();

            let output = run_turbo(tempdir.path(), &["run", "build", "--dry-run=json"]);
            assert_command_success(&output, "workspaceless root package.json normal invocation");
            let json: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
            let packages = json["packages"].as_array().expect("packages array");
            for crate_name in ["app", "lib-a"] {
                assert!(
                    packages.contains(&serde_json::json!(crate_name)),
                    "{crate_name} must be a package, got {packages:?}"
                );
            }
            let app_build = json["tasks"]
                .as_array()
                .expect("tasks array")
                .iter()
                .find(|t| t["taskId"] == "app#build")
                .expect("app#build in graph");
            assert_eq!(app_build["command"], "cargo build --package=app --locked");
        }

        for selection in ["--filter=app", "--filter=app..."] {
            let args = ["run", "build", selection, "--dry-run=json"];
            let baseline = run_turbo(tempdir.path(), &args);
            assert_command_success(&baseline, "native workspace baseline");
            let baseline: serde_json::Value = serde_json::from_slice(&baseline.stdout).unwrap();

            let mut flagged_args = args.to_vec();
            flagged_args.push("--single-package");
            let flagged = run_turbo(tempdir.path(), &flagged_args);
            assert_command_success(&flagged, "native workspace with --single-package");
            let flagged: serde_json::Value = serde_json::from_slice(&flagged.stdout).unwrap();

            assert_eq!(flagged["packages"], baseline["packages"]);
            let task_ids = |json: &serde_json::Value| {
                json["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|task| task["taskId"].as_str().unwrap().to_owned())
                    .collect::<std::collections::BTreeSet<_>>()
            };
            assert_eq!(task_ids(&flagged), task_ids(&baseline));
            assert!(task_ids(&flagged).contains("app#build"));
            let app = flagged["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|task| task["taskId"] == "app#build")
                .unwrap();
            assert_eq!(app["command"], "cargo build --package=app --locked");
            assert_eq!(app["dependencies"], serde_json::json!(["lib-a#build"]));
        }
        assert_eq!(
            tempdir.path().join("package.json").exists(),
            with_root_package_json,
            "execution must not synthesize a JavaScript manifest"
        );
    }
}

#[test]
fn test_pure_cargo_workspace_rejects_malformed_package_json() {
    let tempdir = cargo_tempdir();
    setup_cargo_pure_workspace(tempdir.path());
    fs::write(tempdir.path().join("package.json"), "{").unwrap();

    let output = run_turbo(tempdir.path(), &["build", "--dry-run=json"]);
    let combined = crate::common::combined_output(&output);
    assert!(
        !output.status.success(),
        "malformed package.json must not be treated as absent: {combined}"
    );
    assert!(
        combined.contains("Unable to parse package.json"),
        "expected package.json parse diagnostic, got: {combined}"
    );
}

#[test]
fn test_pure_cargo_workspace_filtered_execution() {
    let tempdir = cargo_tempdir();
    setup_cargo_pure_workspace(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=app", "--log-order", "grouped"],
    );
    assert!(output.status.success(), "cold build failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cache miss"), "expected miss: {stdout}");
    let bin = tempdir
        .path()
        .join("target")
        .join("debug")
        .join(if cfg!(windows) { "app.exe" } else { "app" });
    assert!(bin.exists(), "cargo build must produce the binary");

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("app:build: cache hit"),
        "second app build should be cached: {stdout}"
    );

    fs::remove_file(&bin).unwrap();
    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=app", "--log-order", "grouped"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("app:build: cache hit"),
        "restored app build should be cached: {stdout}"
    );
    assert!(bin.exists(), "deliverable must be restored from cache");

    assert!(
        !tempdir.path().join("package.json").exists(),
        "turbo must not create a package.json during execution"
    );
}

#[test]
fn test_unfiltered_cargo_verification_runs_once_at_workspace_scope() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    let turbo_json_path = tempdir.path().join("turbo.json");
    let mut turbo_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&turbo_json_path).unwrap()).unwrap();
    turbo_json["futureFlags"]["strictTaskEntrypointSelection"] = true.into();
    fs::write(
        turbo_json_path,
        serde_json::to_string_pretty(&turbo_json).unwrap(),
    )
    .unwrap();
    commit_changes(tempdir.path());

    let output = run_turbo(tempdir.path(), &["run", "test", "--dry-run=json"]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = json["tasks"].as_array().unwrap();
    let rust_tests: Vec<_> = tasks
        .iter()
        .filter(|task| {
            task["command"]
                .as_str()
                .is_some_and(|cmd| cmd.starts_with("cargo test"))
        })
        .map(|task| {
            (
                task["taskId"].as_str().unwrap(),
                task["command"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rust_tests,
        [
            (
                "acme#test:bin:app",
                "cargo test --workspace --locked --bin app"
            ),
            ("acme#test:doc", "cargo test --workspace --locked --doc"),
            ("acme#test:lib", "cargo test --workspace --locked --lib"),
        ]
    );
}

#[test]
fn workspace_targets_keep_unified_features_and_run_shared_names_once() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let lib = dir.join("crates/lib-a");
    let app = dir.join("crates/app");
    let manifest = lib.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, format!("{text}\n[features]\nextra = []\n")).unwrap();
    let manifest = app.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        text.replace(
            r#"path = "../lib-a""#,
            r#"path = "../lib-a", features = ["extra"]"#,
        ),
    )
    .unwrap();
    fs::create_dir_all(lib.join("tests")).unwrap();
    fs::create_dir_all(app.join("tests")).unwrap();
    fs::write(
        lib.join("tests/smoke.rs"),
        r#"
        #[cfg(feature = "extra")] #[test] fn unified_feature_case() {}
    "#,
    )
    .unwrap();
    fs::write(app.join("tests/smoke.rs"), r#"
        #[test] fn companion_case() {
            assert!(std::process::Command::new(env!("CARGO_BIN_EXE_app")).status().unwrap().success());
        }
    "#).unwrap();
    commit_changes(dir);
    let tasks = cargo_test_graph(dir, &["run", "test", "--dry=json"]);
    let parent = tasks
        .iter()
        .find(|task| task["taskId"] == "acme#test")
        .unwrap();
    assert_eq!(parent["command"], "<AGGREGATE>");
    assert_eq!(
        parent["dependencies"],
        serde_json::json!([
            "acme#test:bin:app",
            "acme#test:doc",
            "acme#test:integration:smoke",
            "acme#test:lib"
        ])
    );
    assert_eq!(
        tasks.len(),
        5,
        "member tasks must not run alongside workspace tasks"
    );
    let output = run_turbo(dir, &["run", "test", "--force", "--log-order=grouped"]);
    assert_command_success(&output, "workspace test targets");
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for case in ["unified_feature_case", "companion_case", "Doc-tests lib_a"] {
        assert_eq!(logs.matches(case).count(), 1, "{logs}");
    }

    let manifest = app.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{text}\n[[test]]\nname = 'smoke'\ntest = false\n"),
    )
    .unwrap();
    commit_changes(dir);
    let tasks = cargo_test_graph(dir, &["run", "test", "--dry=json"]);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["command"], "cargo test --workspace --locked");
}

#[test]
fn workspace_tests_follow_source_consumers_across_mixed_edits() {
    use serde_json::json;

    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{"tags":["ci"]},"app#build":{"tags":["ci"]}}
    }"#,
    )
    .unwrap();
    let app = dir.join("crates/app/src/main.rs");
    let lib = dir.join("crates/lib-a/src/lib.rs");
    fs::write(&lib, "// header\npub fn value() -> u32 { 1 }\n").unwrap();
    fs::write(&app, "fn main() {}\n").unwrap();
    commit_changes(dir);
    let selected = || {
        let out = inferred_test_run(
            dir,
            &[
                "query",
                r#"query { affectedTasks(base:"HEAD", taskFilter:{has:{field:TAG,value:"ci"}}){withDependencies{items{fullName}}}}"#,
            ],
        );
        assert_command_success(&out, "query affected tasks");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["data"]["affectedTasks"]["withDependencies"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["fullName"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    fs::write(&app, "fn main() { panic!() }\n").unwrap();
    let code = workspace_test_command(dir);
    let tasks = selected();
    assert!(code.contains("--exclude lib-a"), "{code}");
    assert!(
        tasks.iter().any(|t| t.starts_with("acme#test")),
        "{tasks:?}"
    );
    fs::write(&lib, "pub fn value() -> u32 { 1 }\n").unwrap();
    assert_eq!(workspace_test_command(dir), code);
    assert_eq!(selected(), tasks);
    fs::write(&app, "fn main() {}\n").unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");
    let prose = selected();
    assert!(
        !prose.iter().any(|t| t.starts_with("acme#test")),
        "{prose:?}"
    );
    #[cfg(not(windows))]
    {
        let out = run_turbo_with_env(
            dir,
            &[
                "trace",
                "affected",
                "--base",
                "HEAD",
                "--tests",
                "cargo-test",
                "--json",
            ],
            &[("TURBO_EXPERIMENTAL_TRACE", "1")],
        );
        assert_command_success(&out, "trace source edit");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["affectedTests"]["length"], 0, "{json}");
    }
    fs::write(
        &app,
        "fn main() { let _ = include_str!(\"../../lib-a/src/lib.rs\"); }\n",
    )
    .unwrap();
    commit_changes(dir);
    fs::write(&lib, "// new header\npub fn value() -> u32 { 1 }\n").unwrap();
    assert_eq!(workspace_test_command(dir), code);
    assert!(selected().iter().any(|t| t.starts_with("acme#test")));

    // Mirror a package-level CI query: a native build feeds a separate
    // command and the workspace test inherits unrelated explicit inputs.
    fs::write(&app, "fn main() {}\n").unwrap();
    fs::write(dir.join("turbo.json"), json!({
        "futureFlags":{"experimentalCargoWorkspaces":true,"experimentalTaskCommand":true},
        "tasks":{
            "acme#test":{"tags":["ci"], "inputs":["$TURBO_DEFAULT$", "$TURBO_ROOT$/version.txt"]},
            "app#verify":{"tags":["ci"],"command":["echo", "verify"],"dependsOn":["lib-a#build"],"inputs":["version.txt"]}
        }
    }).to_string()).unwrap();
    commit_changes(dir);
    fs::write(&lib, "pub fn value() -> u32 { 1 }\n").unwrap();
    let prose = selected();
    assert!(
        !prose
            .iter()
            .any(|t| t.starts_with("acme#test") || t == "app#verify"),
        "{prose:?}"
    );
    fs::write(&lib, "pub fn value() -> u32 { 2 }\n").unwrap();
    let changed = selected();
    assert!(changed.iter().any(|t| t == "app#verify"), "{changed:?}");
    assert!(
        changed.iter().any(|t| t.starts_with("acme#test")),
        "{changed:?}"
    );

    // Configured inputs and command overrides are separate contracts, even
    // if the task name happens to match the inferred workspace command.
    fs::write(&app, "fn main() {}\n").unwrap();
    for task in [
        json!({"tags":["ci"], "inputs":["crates/**/*.rs"]}),
        json!({"tags":["ci"], "command":["echo", "custom"]}),
    ] {
        let config = json!({
            "futureFlags":{
                "experimentalCargoWorkspaces":true,
                "affectedUsingTaskInputs":true,
                "experimentalTaskCommand":true
            },
            "tasks":{"acme#test":task}
        });
        fs::write(dir.join("turbo.json"), config.to_string()).unwrap();
        commit_changes(dir);
        let mut text = fs::read_to_string(&lib).unwrap();
        text.push_str("// prose\n");
        fs::write(&lib, text).unwrap();
        let tasks = selected();
        assert!(
            tasks.iter().any(|t| t.starts_with("acme#test")),
            "{config}: {tasks:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn query_test_selection_applies_trace_cache_retention() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{"tags":["ci"]}}
    }"#,
    )
    .unwrap();
    let app = dir.join("crates/app/src/main.rs");
    let lib = dir.join("crates/lib-a/src/lib.rs");
    fs::write(&lib, "// header\npub fn value() -> u32 { 1 }\n").unwrap();
    fs::write(&app, "fn main() {}\n").unwrap();
    commit_changes(dir);
    fs::write(&app, "fn main() { panic!() }\n").unwrap();

    let xdg_cache = dir.join(".test-home").join("cache");
    let xdg_cache_str = xdg_cache.to_str().unwrap();
    let query = |extra_env: &[(&str, &str)]| -> Vec<String> {
        let mut env = vec![("XDG_CACHE_HOME", xdg_cache_str)];
        env.extend_from_slice(extra_env);
        let output = inferred_test_run_with_env(
            dir,
            &[
                "query",
                r#"query { affectedTasks(base:"HEAD", taskFilter:{has:{field:TAG,value:"ci"}}){withDependencies{items{fullName}}}}"#,
            ],
            &env,
        );
        assert_command_success(&output, "query affected tasks");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut names: Vec<String> = json["data"]["affectedTasks"]["withDependencies"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["fullName"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };

    let cache = if cfg!(target_os = "macos") {
        dir.join(".test-home/Library/Caches/turbo/trace")
    } else {
        xdg_cache.join("turbo/trace")
    };
    let first = query(&[]);
    assert!(
        first.iter().any(|name| name.starts_with("acme#test")),
        "{first:?}"
    );
    let mut files = Vec::new();
    walk_files(&cache, &mut files);
    assert!(
        files.iter().any(|name| name != "graph-dir"),
        "query wrote no trace caches in {}: {files:?}",
        cache.display()
    );

    let second = query(&[("TURBO_CACHE_MAX_SIZE", "1B")]);
    assert_eq!(second, first);
    let mut remaining = Vec::new();
    walk_files(&cache, &mut remaining);
    let remaining: Vec<String> = remaining
        .into_iter()
        .filter(|name| name != "graph-dir")
        .collect();
    assert!(
        remaining.is_empty(),
        "query left trace cache files past cacheMaxSize: {remaining:?}"
    );
    assert!(dir.join(".turbo/trace/graph.json").is_file());
}

#[cfg(unix)]
fn walk_files(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            walk_files(&entry.path(), out);
        } else {
            out.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
}

#[test]
fn workspace_test_inputs_follow_harnesses() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    for path in ["examples", "tests/smoke", "src/bin"] {
        fs::create_dir_all(app.join(path)).unwrap();
    }
    fs::write(app.join("src/bin/helper.rs"), "fn main() {}").unwrap();
    fs::write(app.join("tests/smoke/main.rs"), "mod cases;").unwrap();
    fs::write(app.join("tests/smoke/cases.rs"), "fn main() {}\n").unwrap();
    fs::write(app.join("tests/shared.rs"), "#[test] fn shared() {}").unwrap();
    fs::write(app.join("examples/demo.rs"), "fn main() {}\n").unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags": {"experimentalCargoWorkspaces": true},
        "tasks": {"acme#test": {"tags":["ci"]}}
    }"#,
    )
    .unwrap();
    commit_changes(dir);
    let args = [
        "run",
        "acme#test:unit",
        "acme#test:integration",
        "acme#test:examples",
        "acme#test:doc",
        "--dry=json",
    ];
    let before = dry_run_task_hashes(dir, &args);
    let integration_file = app.join("tests/smoke/cases.rs");
    fs::write(&integration_file, "fn main() {}\nconst _: () = ();\n").unwrap();
    let after = dry_run_task_hashes(dir, &args);
    for (group, should_change) in [
        ("unit", false),
        ("integration", true),
        ("examples", false),
        ("doc", true),
    ] {
        assert_hash_change(
            &before,
            &after,
            &format!("acme#test:{group}"),
            should_change,
            "tests/smoke/cases.rs",
        );
    }
    let query = run_turbo(
        dir,
        &[
            "query",
            r#"query { affectedTasks(base: "HEAD", taskFilter: {has: {field: TAG, value: "ci"}}) { withDependencies { items { fullName } } } }"#,
        ],
    );
    assert_command_success(&query, "query affected test groups");
    let result: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    let mut names: Vec<_> = result["data"]["affectedTasks"]["withDependencies"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["fullName"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["acme#test:doc", "acme#test:integration"],
        "{result}"
    );
}

#[test]
fn workspace_test_inputs_preserve_explicit_and_build_script_reads() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    fs::create_dir_all(app.join("tests")).unwrap();
    for file in ["smoke", "data"] {
        fs::write(app.join(format!("tests/{file}.rs")), "#[test] fn case() {}").unwrap();
    }
    fs::write(
        app.join("build.rs"),
        r#"fn main() { println!("cargo:rerun-if-changed=tests/data.rs"); }"#,
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags": {"experimentalCargoWorkspaces": true, "experimentalTaskCommand": true},
        "tasks": {
            "acme#test:lib": {"inputs":["$TURBO_DEFAULT$", "crates/app/tests/smoke.rs"]},
            "acme#test:bin:app": {"command":["cargo", "test", "--workspace"]}
        }
    }"#,
    )
    .unwrap();
    commit_changes(dir);
    let graph = cargo_test_graph(
        dir,
        &[
            "run",
            "acme#test:lib",
            "acme#test:doc",
            "acme#test:bin:app",
            "--dry=json",
        ],
    );
    assert_eq!(graph.len(), 3);
    for task in graph {
        let inputs = &task["inputs"];
        assert!(
            inputs["crates/app/tests/data.rs"].is_string(),
            "{}",
            task["taskId"]
        );
        assert!(
            inputs["crates/app/tests/smoke.rs"].is_string(),
            "{}",
            task["taskId"]
        );
    }
}

#[test]
fn workspace_test_batches_share_settings_and_preserve_build_only_examples() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    for path in ["examples", "tests", "src/bin"] {
        fs::create_dir_all(app.join(path)).unwrap();
    }
    fs::write(app.join("examples/demo.rs"), "fn main() { panic!() }\n").unwrap();
    fs::write(
        app.join("src/bin/helper.rs"),
        "fn main() {}\n#[test] fn helper_case() {}\n",
    )
    .unwrap();
    fs::write(app.join("tests/one.rs"), "#[test] fn first_case() {}\n").unwrap();
    fs::write(app.join("tests/two.rs"), "#[test] fn second_case() {}\n").unwrap();
    fs::write(dir.join("shared.txt"), "fixture").unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags": {"experimentalCargoWorkspaces": true},
        "tasks": {"acme#test": {"tags":["ci"], "inputs":["$TURBO_DEFAULT$", "shared.txt"]}}
    }"#,
    )
    .unwrap();
    commit_changes(dir);
    let graph = cargo_test_graph(dir, &["run", "test", "--dry=json"]);
    assert_eq!(graph.len(), 5);
    let task = |id: &str| graph.iter().find(|item| item["taskId"] == id).unwrap();
    assert_eq!(
        task("acme#test")["dependencies"],
        serde_json::json!([
            "acme#test:doc",
            "acme#test:examples",
            "acme#test:integration",
            "acme#test:unit"
        ])
    );
    assert_eq!(
        task("acme#test:examples")["command"],
        "cargo build --workspace --locked --profile test --examples"
    );
    let direct = cargo_test_graph(dir, &["run", "acme#test:unit", "--dry=json"]);
    assert_eq!(direct[0]["hash"], task("acme#test:unit")["hash"]);
    assert!(direct[0]["inputs"]["shared.txt"].is_string());
    let query = run_turbo(
        dir,
        &[
            "query",
            r#"query { package(name: "acme") { tasks(filter: {has: {field: TAG, value: "ci"}}) { items { fullName command } } } }"#,
        ],
    );
    assert_command_success(&query, "query tagged native commands");
    let result: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    let items = result["data"]["package"]["tasks"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), graph.len());
    for item in items {
        let id = item["fullName"].as_str().unwrap();
        if id == "acme#test" {
            assert!(item["command"].is_null());
        } else {
            assert_eq!(task(id)["command"], item["command"]);
        }
    }
    let output = run_turbo(dir, &["run", "test", "--force", "--log-order=grouped"]);
    assert_command_success(&output, "run workspace batches");
    let logs = String::from_utf8_lossy(&output.stdout);
    for case in ["first_case", "second_case", "helper_case"] {
        assert_eq!(logs.matches(case).count(), 1, "{logs}");
    }
    fs::write(
        app.join("examples/demo.rs"),
        "compile_error!(\"broken example\");",
    )
    .unwrap();
    let output = run_turbo(dir, &["run", "acme#test:examples", "--force"]);
    assert!(
        !output.status.success(),
        "broken examples must fail the build"
    );
}

#[test]
fn workspace_test_filters_apply_before_expansion_and_harness_arguments() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let manifest = dir.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!(
            "{original}\n[workspace.metadata.turborepo.test]\nexclude = ['lib-*']\nskip = \
             ['paused']\n"
        ),
    )
    .unwrap();
    let app = dir.join("crates/app");
    fs::create_dir_all(app.join("tests")).unwrap();
    // Keep the sibling binary harness analyzable so function selection can
    // safely inspect every harness sharing this invocation.
    fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
    let source = app.join("tests/smoke.rs");
    let original = r#"fn value() -> usize { 1 }
#[test] fn kept() { value(); }
#[test] fn paused_case() { value(); }
#[test] fn kep() {}
"#;
    fs::write(&source, original).unwrap();
    commit_changes(dir);
    let graph = cargo_test_graph(dir, &["run", "test", "--dry=json"]);
    assert_eq!(graph.len(), 3);
    let smoke = graph
        .iter()
        .find(|item| item["taskId"] == "acme#test:integration:smoke")
        .unwrap();
    assert_eq!(
        smoke["command"],
        "cargo test --workspace --locked --exclude lib-a --test smoke -- --skip paused"
    );
    let output = run_turbo(
        dir,
        &[
            "run",
            "acme#test:integration:smoke",
            "--force",
            "--",
            "--nocapture",
            "kept",
        ],
    );
    assert_command_success(&output, "share the test harness separator");
    assert!(String::from_utf8_lossy(&output.stdout).contains("kept ... ok"));
    // `kep` is unrelated but overlaps `kept`. `paused_case` calls the
    // changed function but the configured substring still excludes it.
    fs::write(&source, original.replace("{ 1 }", "{ 2 }")).unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a --test smoke -- --exact --skip=kep \
         --skip=paused_case"
    );
    let output = inferred_test_run(dir, &["run", "acme#test", "--force"]);
    assert_command_success(&output, "skip both unrelated and paused tests");
    assert!(String::from_utf8_lossy(&output.stdout).contains("kept ... ok"));
    fs::write(source, "#[test] fn edited() {}\n").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a --test smoke -- --skip paused"
    );
}

#[test]
fn test_cargo_library_test_can_be_filtered() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "test",
            "--filter=lib-a",
            "--force",
            "--log-order=grouped",
        ],
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "filtered test failed: {combined}");
    assert!(
        combined.contains("lib-a:test"),
        "expected the library test task to execute: {combined}"
    );
    assert!(
        !combined.contains("No tasks were executed"),
        "filtered library tests must not be a no-op: {combined}"
    );
}

fn cargo_test_graph(dir: &Path, args: &[&str]) -> Vec<serde_json::Value> {
    let output = run_turbo(dir, args);
    assert_command_success(&output, "inspect Cargo test graph");
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["tasks"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn cargo_package_tests_are_addressable_in_the_execution_graph() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    fs::create_dir_all(app.join("tests")).unwrap();
    fs::write(
        app.join("src/lib.rs"),
        "/// ```\n/// assert!(true);\n/// ```\npub fn documented() {}\n#[test] fn library_case() \
         {}\n",
    )
    .unwrap();
    fs::write(
        app.join("src/main.rs"),
        "fn main() {}\n#[test] fn binary_case() {}\n",
    )
    .unwrap();
    fs::write(app.join("tests/smoke.rs"), r#"
        #[test] fn launch_case() {
            assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
            assert!(std::process::Command::new(env!("CARGO_BIN_EXE_app")).status().unwrap().success());
        }
    "#).unwrap();
    commit_changes(dir);
    let tasks = cargo_test_graph(dir, &["run", "app#test", "--dry=json"]);
    let task = |id: &str| tasks.iter().find(|task| task["taskId"] == id).unwrap();
    assert_eq!(task("app#test")["command"], "<AGGREGATE>");
    assert_eq!(
        task("app#test")["dependencies"],
        serde_json::json!([
            "app#test:bin:app",
            "app#test:doc",
            "app#test:integration:smoke",
            "app#test:lib"
        ])
    );
    let smoke = task("app#test:integration:smoke");
    assert_eq!(
        smoke["command"],
        "cargo test --package=app --locked --test smoke"
    );
    assert!(
        smoke["inputs"]["../lib-a/src/lib.rs"].is_string(),
        "{smoke}"
    );
    let output = run_turbo(dir, &["run", "app#test", "--force", "--log-order=grouped"]);
    assert_command_success(&output, "execute Cargo test graph");
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for case in [
        "library_case",
        "binary_case",
        "launch_case",
        "Doc-tests app",
    ] {
        assert_eq!(logs.matches(case).count(), 1, "{logs}");
    }
    fs::write(
        app.join("src/lib.rs"),
        "/// ```\n/// panic!(\"failing doctest\");\n/// ```\npub fn documented() {}\n",
    )
    .unwrap();
    let output = run_turbo(dir, &["run", "test", "--filter=app", "--force"]);
    assert!(
        !output.status.success(),
        "doctest failure must fail the aggregate"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("failing doctest")
            || String::from_utf8_lossy(&output.stderr).contains("failing doctest"),
        "{output:?}"
    );
}

#[test]
fn cargo_test_overrides_and_arguments_preserve_the_requested_scope() {
    let temp = cargo_tempdir();
    let dir = temp.path();
    setup_cargo_pure_workspace(dir);
    fs::create_dir_all(dir.join("crates/app/tests")).unwrap();
    fs::write(
        dir.join("crates/app/tests/smoke.rs"),
        "#[test] fn selected() {}\n#[test] fn unselected() {panic!()}\n",
    )
    .unwrap();
    let selected = run_turbo(
        dir,
        &[
            "run",
            "app#test:integration:smoke",
            "--",
            "--exact",
            "selected",
        ],
    );
    assert_command_success(&selected, "forward harness arguments to one target");
    for args in [
        &["run", "app#test", "--dry=json", "--only"][..],
        &["run", "app#test", "--dry=json", "--", "launch_case"],
    ] {
        let tasks = cargo_test_graph(dir, args);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["command"], "cargo test --package=app --locked");
    }
    fs::write(
        dir.join("turbo.json"),
        r#"{"futureFlags":{"experimentalCargoWorkspaces":true},"tasks":{"test":{"cache":false}}}"#,
    )
    .unwrap();
    let configured = cargo_test_graph(dir, &["run", "app#test", "--dry=json"]);
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0]["resolvedTaskDefinition"]["cache"], false);
    assert_eq!(
        configured[0]["command"],
        "cargo test --package=app --locked"
    );
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags": {"experimentalCargoWorkspaces": true},
        "tasks": {"app#test:integration:smoke": {"cache": false, "dependsOn": ["test:bin:app"]}}
    }"#,
    )
    .unwrap();
    let tasks = cargo_test_graph(dir, &["run", "app#test:integration:smoke", "--dry=json"]);
    let smoke = tasks
        .iter()
        .find(|task| task["taskId"] == "app#test:integration:smoke")
        .unwrap();
    assert_eq!(smoke["resolvedTaskDefinition"]["cache"], false);
    assert_eq!(
        smoke["dependencies"],
        serde_json::json!(["app#test:bin:app"])
    );
    assert_eq!(
        smoke["command"],
        "cargo test --package=app --locked --test smoke"
    );
}

#[test]
fn test_cargo_format_formats_selected_crate() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("crates/lib-a/src/lib.rs"),
        "pub fn greeting()->&'static str{\"hello from lib-a\"}\n",
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["format", "--filter=lib-a"]);
    assert_command_success(&output, "cargo format");
    assert_eq!(
        fs::read_to_string(tempdir.path().join("crates/lib-a/src/lib.rs")).unwrap(),
        "pub fn greeting() -> &'static str {\n    \"hello from lib-a\"\n}\n"
    );
}

#[test]
fn test_query_package_config_can_disable_implicit_cargo_task() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {}
}"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join("crates/app/turbo.json"),
        r#"{
  "extends": ["//"],
  "tasks": { "build": { "extends": false } }
}"#,
    )
    .unwrap();
    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "{ package(name: \"app\") { tasks { items { name } } } }",
        ],
    );
    assert_command_success(&output, "query package-specific Cargo override");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let names = json["data"]["package"]["tasks"]["items"]
        .as_array()
        .expect("app task list");
    assert!(!names.iter().any(|task| task["name"] == "build"));
    assert!(names.iter().any(|task| task["name"] == "run"));
}

#[test]
fn test_ls_and_query_show_implicit_cargo_task_commands() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {}
}"#,
    )
    .unwrap();
    commit_changes(tempdir.path());

    let output = run_turbo(tempdir.path(), &["ls", "app", "--output", "json"]);
    assert!(output.status.success(), "ls failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    insta::assert_json_snapshot!("cargo_native_tasks_ls", json["packages"][0]["tasks"]);

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { package(name: \"app\") { tasks { items { name script command } } } }",
        ],
    );
    assert!(output.status.success(), "query failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    insta::assert_json_snapshot!("cargo_native_tasks_query", json["data"]["package"]["tasks"]);

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "{ package(name: \"acme\") { tasks { items { name command } } } }",
        ],
    );
    assert_command_success(&output, "aggregate query");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = json["data"]["package"]["tasks"]["items"]
        .as_array()
        .expect("aggregate task list");
    assert!(tasks.iter().any(|task| {
        task["name"] == "test:lib" && task["command"] == "cargo test --workspace --locked --lib"
    }));

    let output = run_turbo(
        tempdir.path(),
        &["run", "test", "--filter=acme", "--dry-run=json"],
    );
    assert_command_success(&output, "aggregate dry-run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let task = json["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == "acme#test"))
        .expect("aggregate task in dry-run");
    assert_eq!(task["command"], "<AGGREGATE>");
    assert_eq!(task["directory"], "");
    let expected_log = turborepo_types::TaskLogSpec::new(
        "acme",
        turbopath::AnchoredSystemPath::empty(),
        "test",
        Some("acme"),
    )
    .disk_path()
    .to_string();
    assert_eq!(
        task["logFile"].as_str().map(Path::new),
        Some(Path::new(&expected_log))
    );

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=js-pkg", "--dry-run=json"],
    );
    assert!(
        output.status.success(),
        "filtered JS build failed: {output:?}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["tasks"].as_array().is_some_and(Vec::is_empty));

    let output = run_turbo(tempdir.path(), &["run", "biuld", "--filter=app"]);
    assert!(!output.status.success(), "unknown task must fail");
}

#[test]
fn test_query_affected_packages_task_inputs_cross_toolchain() {
    use serde_json::json;

    for flag in [None, Some(false), Some(true)] {
        let tempdir = cargo_tempdir();
        let dir = tempdir.path();
        setup_cargo_monorepo(dir);
        let mut config = json!({
            "futureFlags": {"experimentalCargoWorkspaces": true},
            "tasks": {
                "build": {"dependsOn": ["^build"]},
                "js-pkg#build": {"dependsOn": ["app#build"]}
            }
        });
        if let Some(flag) = flag {
            config["futureFlags"]["affectedUsingTaskInputs"] = json!(flag);
        }
        fs::write(dir.join("turbo.json"), config.to_string()).unwrap();
        let gitignore = fs::read_to_string(dir.join(".gitignore")).unwrap();
        fs::write(
            dir.join(".gitignore"),
            format!("{gitignore}\n.test-home/\n"),
        )
        .unwrap();
        let commit = std::process::Command::new("git")
            .args([
                "commit",
                "-am",
                "Configure cross-toolchain query",
                "--quiet",
            ])
            .current_dir(dir)
            .output()
            .unwrap();
        assert_command_success(&commit, "commit query configuration before source change");
        fs::write(
            dir.join("crates/app/src/main.rs"),
            "fn main() { println!(\"changed\"); }\n",
        )
        .unwrap();
        let diff = std::process::Command::new("git")
            .args(["diff", "--name-only", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert_command_success(&diff, "check source-only query diff");
        assert_eq!(
            String::from_utf8_lossy(&diff.stdout).trim(),
            "crates/app/src/main.rs"
        );

        let output = run_turbo(
            dir,
            &[
                "query",
                r#"{ affectedPackages(base: "HEAD") { length items { name } } }"#,
            ],
        );
        assert_command_success(&output, "query cross-toolchain affected packages");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(result.get("errors").is_none(), "{result}");
        let mut expected = vec![json!({"name": "acme"}), json!({"name": "app"})];
        if flag == Some(true) {
            expected.push(json!({"name": "js-pkg"}));
        }
        assert_eq!(
            result["data"]["affectedPackages"],
            json!({"length": expected.len(), "items": expected}),
            "affectedUsingTaskInputs={flag:?}"
        );
    }
}

#[test]
fn test_affected_includes_cargo_dev_dependency_cycles() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("crates/lib-a-test-util/src/lib.rs"),
        "pub fn expected_greeting() -> &'static str { lib_a::greeting() }\n",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks(tasks: [\"test\"]) { items { name package { name } } } }",
        ],
    );
    assert!(output.status.success(), "query failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    assert!(
        tasks
            .iter()
            .any(|task| task["name"] == "test" && task["package"]["name"] == "lib-a"),
        "lib-a#test must be affected by its cycle-closing dev dependency: {tasks:?}"
    );
}

#[test]
fn test_affected_tasks_include_implicit_cargo_commands() {
    let tempdir = cargo_tempdir();
    setup_cargo_monorepo(tempdir.path());
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": {}
}"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join("crates/app/src/main.rs"),
        "fn main() { println!(\"changed\"); }\n",
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "query",
            "query { affectedTasks(tasks: [\"build\", \"lint\"]) { items { name package { name } \
             } } }",
        ],
    );
    assert!(output.status.success(), "query failed: {output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = json["data"]["affectedTasks"]["items"].as_array().unwrap();
    assert!(
        tasks
            .iter()
            .any(|task| task["name"] == "build" && task["package"]["name"] == "app")
    );
    assert!(
        tasks
            .iter()
            .any(|task| task["name"] == "lint" && task["package"]["name"] == "app")
    );
}

const LEFT_PAD_LOCK_ENTRY: &str = r#""node_modules/left-pad": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.0.0.tgz",
      "integrity": "sha512-left-pad-1.0.0",
      "dev": true
    },
    "node_modules/js-pkg""#;

fn setup_root_dependency_monorepo(dir: &Path, affected_using_task_inputs: Option<bool>) {
    use serde_json::json;

    setup_cargo_monorepo(dir);
    let package_json = dir.join("package.json");
    let mut root: serde_json::Value =
        serde_json::from_slice(&fs::read(&package_json).unwrap()).unwrap();
    root["devDependencies"] = json!({"js-pkg": "*", "left-pad": "1.0.0"});
    root["scripts"] = json!({"lint": "echo lint"});
    fs::write(&package_json, serde_json::to_vec_pretty(&root).unwrap()).unwrap();

    let lockfile = dir.join("package-lock.json");
    let lock = fs::read_to_string(&lockfile)
        .unwrap()
        .replace(
            r#""workspaces": ["packages/**"]
    },"#,
            r#""workspaces": ["packages/**"],
      "devDependencies": {"js-pkg": "*", "left-pad": "1.0.0"}
    },"#,
        )
        .replace(r#""node_modules/js-pkg""#, LEFT_PAD_LOCK_ENTRY);
    assert!(lock.contains("left-pad-1.0.0.tgz"), "lockfile edit applied");
    fs::write(&lockfile, lock).unwrap();
    fs::write(
        dir.join("packages/js-pkg/index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();

    let mut config = json!({
        "futureFlags": {"experimentalCargoWorkspaces": true},
        "tasks": {
            "build": {"outputs": ["dist/**"], "dependsOn": ["^build"]},
            "app#build": {"dependsOn": ["^build"], "inputs": ["src/**"]},
            "acme#build": {
                "dependsOn": ["^build"],
                "inputs": ["Cargo.toml", "Cargo.lock", "crates/**"]
            },
            "//#lint": {}
        }
    });
    if let Some(flag) = affected_using_task_inputs {
        config["futureFlags"]["affectedUsingTaskInputs"] = json!(flag);
    }
    fs::write(dir.join("turbo.json"), config.to_string()).unwrap();
    let gitignore = fs::read_to_string(dir.join(".gitignore")).unwrap();
    fs::write(
        dir.join(".gitignore"),
        format!("{gitignore}\n.test-home/\n"),
    )
    .unwrap();

    let commit = std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&commit, "stage root dependency fixture");
    let commit = std::process::Command::new("git")
        .args(["commit", "-m", "Add root dependencies", "--quiet"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&commit, "commit root dependency fixture");
}

fn dry_run_task_hashes(dir: &Path, args: &[&str]) -> std::collections::BTreeMap<String, String> {
    let output = run_turbo(dir, args);
    assert_command_success(&output, "dry run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| {
            (
                task["taskId"].as_str().unwrap().to_string(),
                task["hash"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn assert_hash_change(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
    task: &str,
    expect_changed: bool,
    context: &str,
) {
    let before_hash = before
        .get(task)
        .unwrap_or_else(|| panic!("{task} in {before:?}"));
    let after_hash = after
        .get(task)
        .unwrap_or_else(|| panic!("{task} in {after:?}"));
    assert_eq!(
        before_hash != after_hash,
        expect_changed,
        "{task}: {context} (before {before_hash}, after {after_hash})"
    );
}

const ROOT_DEPENDENCY_DRY_RUN: &[&str] = &["run", "build", "//#lint", "--dry=json"];

#[test]
fn test_root_javascript_dependency_does_not_change_cargo_task_hashes() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_root_dependency_monorepo(dir, None);
    let before = dry_run_task_hashes(dir, ROOT_DEPENDENCY_DRY_RUN);

    fs::write(
        dir.join("packages/js-pkg/index.js"),
        "module.exports = 2;\n",
    )
    .unwrap();
    let after = dry_run_task_hashes(dir, ROOT_DEPENDENCY_DRY_RUN);

    for task in ["app#build", "lib-a#build"] {
        assert_hash_change(
            &before,
            &after,
            task,
            false,
            "Cargo tasks must not consume root JavaScript dependencies",
        );
    }
    for task in ["js-pkg#build", "//#lint"] {
        assert_hash_change(
            &before,
            &after,
            task,
            true,
            "JavaScript and root tasks still consume root JavaScript dependencies",
        );
    }
}

#[test]
fn test_root_external_dependency_bump_does_not_change_cargo_task_hashes() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_root_dependency_monorepo(dir, None);
    let before = dry_run_task_hashes(dir, ROOT_DEPENDENCY_DRY_RUN);

    for file in ["package.json", "package-lock.json"] {
        let path = dir.join(file);
        let contents = fs::read_to_string(&path)
            .unwrap()
            .replace(r#""left-pad": "1.0.0""#, r#""left-pad": "1.1.0""#)
            .replace(
                r#""version": "1.0.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.0.0.tgz""#,
                r#""version": "1.1.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.1.0.tgz""#,
            );
        fs::write(path, contents).unwrap();
    }
    let after = dry_run_task_hashes(dir, ROOT_DEPENDENCY_DRY_RUN);

    for task in ["app#build", "lib-a#build"] {
        assert_hash_change(
            &before,
            &after,
            task,
            false,
            "Cargo tasks must not consume root external dependencies",
        );
    }
    for task in ["js-pkg#build", "//#lint"] {
        assert_hash_change(
            &before,
            &after,
            task,
            true,
            "JavaScript and root tasks still consume root external dependencies",
        );
    }
}

#[test]
fn test_root_javascript_dependency_change_does_not_affect_cargo_tasks() {
    use serde_json::json;

    for flag in [None, Some(false), Some(true)] {
        let tempdir = cargo_tempdir();
        let dir = tempdir.path();
        setup_root_dependency_monorepo(dir, flag);
        fs::write(
            dir.join("packages/js-pkg/index.js"),
            "module.exports = 2;\n",
        )
        .unwrap();

        let query = |query: &str| -> serde_json::Value {
            let output = run_turbo(dir, &["query", query]);
            assert_command_success(&output, "affected query");
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(result.get("errors").is_none(), "{result}");
            result
        };
        let affected_run = || -> Vec<String> {
            let output = run_turbo_with_env(
                dir,
                &["run", "build", "--affected", "--dry=json"],
                &[("TURBO_SCM_BASE", "HEAD")],
            );
            assert_command_success(&output, "affected dry run");
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            json["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| task["taskId"].as_str().unwrap().to_string())
                .collect()
        };

        let packages =
            query(r#"{ affectedPackages(base: "HEAD") { items { name reason { __typename } } } }"#);
        assert_eq!(
            packages["data"]["affectedPackages"]["items"],
            json!([
                {"name": "//", "reason": {"__typename": "RootInternalDepChanged"}},
                {"name": "js-pkg", "reason": {"__typename": "RootInternalDepChanged"}},
            ]),
            "affectedUsingTaskInputs={flag:?}"
        );

        let tasks = query(
            r#"{ affectedTasks(base: "HEAD", tasks: ["build"]) { items { name package { name } reason { __typename ... on TaskAllChanged { description } } } } }"#,
        );
        let changed: Vec<String> = tasks["data"]["affectedTasks"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|task| task["reason"]["description"] != "required by an affected task")
            .map(|task| {
                format!(
                    "{}#{}",
                    task["package"]["name"].as_str().unwrap(),
                    task["name"].as_str().unwrap()
                )
            })
            .collect();
        assert!(
            changed.contains(&"js-pkg#build".to_string()),
            "js-pkg#build is affected, affectedUsingTaskInputs={flag:?}: {tasks}"
        );
        for task in ["app#build", "lib-a#build", "lib-a-test-util#build"] {
            assert!(
                !changed.contains(&task.to_string()),
                "{task} is not affected, affectedUsingTaskInputs={flag:?}: {tasks}"
            );
        }

        let selected = affected_run();
        assert!(
            selected.contains(&"js-pkg#build".to_string()),
            "--affected selects js-pkg#build, affectedUsingTaskInputs={flag:?}: {selected:?}"
        );
        assert!(
            !selected.contains(&"app#build".to_string()),
            "--affected must not select app#build, affectedUsingTaskInputs={flag:?}: {selected:?}"
        );

        fs::write(
            dir.join("crates/app/src/main.rs"),
            "fn main() { println!(\"changed\"); }\n",
        )
        .unwrap();
        let selected = affected_run();
        assert!(
            selected.contains(&"app#build".to_string()),
            "a Cargo source edit still selects app#build, affectedUsingTaskInputs={flag:?}: \
             {selected:?}"
        );
    }
}

/// The fixture is outside the checkout, so rustup cannot see the repo's
/// nightly override. Use the same toolchain that built the tests.
fn inferred_test_run(dir: &Path, args: &[&str]) -> std::process::Output {
    inferred_test_run_with_env(dir, args, &[])
}

fn inferred_test_run_with_env(
    dir: &Path,
    args: &[&str],
    environment: &[(&str, &str)],
) -> std::process::Output {
    let toolchain = active_rustup_toolchain().expect("test toolchain is managed by rustup");
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut all = vec![("TURBO_SCM_BASE", "HEAD"), ("RUSTUP_TOOLCHAIN", &toolchain)];
    all.extend_from_slice(environment);
    run_turbo_with_env(&dir, args, &all)
}

fn workspace_test_task(dir: &Path) -> serde_json::Value {
    let output = inferred_test_run(dir, &["run", "acme#test", "--dry-run=json"]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let tasks = json["tasks"].as_array().expect("tasks array");
    let task = tasks
        .iter()
        .find(|task| task["taskId"] == "acme#test")
        .expect("acme#test in graph");
    task.clone()
}

fn workspace_test_command(dir: &Path) -> String {
    workspace_test_task(dir)["command"]
        .as_str()
        .expect("a command")
        .to_owned()
}

#[cfg(windows)]
#[test]
fn test_inferred_workspace_test_tracks_drive_qualified_fixtures() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let fixture = dir.join("shared").join("input.txt");
    fs::create_dir(dir.join("shared")).unwrap();
    for path in [
        fixture.display().to_string(),
        fixture.display().to_string().replace('\\', "/"),
        r"D:\dev\checkout\shared\input.txt".to_owned(),
    ] {
        fs::write(&fixture, "before").unwrap();
        fs::write(
            dir.join("crates/app/src/main.rs"),
            format!(
                r##"fn main() {{}}
#[test] fn fixture() {{ std::fs::read_to_string(r#"{path}"#).unwrap(); }}"##
            ),
        )
        .unwrap();
        commit_changes(dir);
        fs::write(&fixture, "after").unwrap();
        assert_eq!(
            workspace_test_command(dir),
            "cargo test --workspace --locked --exclude lib-a",
            "{path}"
        );
    }
}

#[cfg(windows)]
#[test]
fn test_inferred_workspace_test_keeps_root_listing_changes() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    fs::write(
        dir.join("crates/app/src/main.rs"),
        r#"fn main() {}
#[test] fn root() { std::fs::read_dir("../..").unwrap(); }"#,
    )
    .unwrap();
    commit_changes(dir);
    fs::write(dir.join("new-fixture.txt"), "added").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a"
    );
}

#[cfg(windows)]
#[test]
fn test_inferred_workspace_test_ignores_unrelated_tool_junction() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let tools = cargo_tempdir();
    let state = dir.join(".turbo");
    fs::create_dir_all(&state).unwrap();
    create_directory_link(tools.path(), &state.join("bin"));
    fs::write(dir.join("crates/app/src/main.rs"), "fn main() {}\n").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn test_inferred_workspace_test_tracks_relative_directory_symlinks() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    let data = dir.join("shared/data.txt");
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(&data, "before").unwrap();
    fs::create_dir(app.join("fixtures")).unwrap();
    let alias = app.join("fixtures/alias");
    let target = Path::new("..").join("..").join("..").join("shared");
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &alias).unwrap();
    #[cfg(windows)]
    if let Err(err) = std::os::windows::fs::symlink_dir(target, &alias) {
        // ERROR_PRIVILEGE_NOT_HELD on hosts without Developer Mode.
        if err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("could not create fixture symlink: {err}");
    }
    assert_eq!(
        fs::read_to_string(alias.join("data.txt")).unwrap(),
        "before"
    );
    fs::write(
        app.join("src/main.rs"),
        r#"fn main() {}
#[test] fn fixture() { std::fs::read_to_string("fixtures/alias/data.txt").unwrap(); }"#,
    )
    .unwrap();
    commit_changes(dir);
    for text in ["after", "changed again"] {
        fs::write(&data, text).unwrap();
        assert_eq!(
            workspace_test_command(dir),
            "cargo test --workspace --locked --exclude lib-a"
        );
    }
}

#[cfg(windows)]
#[test]
fn test_inferred_workspace_test_falls_back_for_fixture_junctions() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates").join("app");
    let actual = app.join("fixtures").join("actual");
    fs::create_dir_all(&actual).unwrap();
    fs::write(actual.join("data.txt"), "before").unwrap();
    fs::write(
        app.join("src/main.rs"),
        r#"fn main() {}
#[test] fn fixture() { std::fs::read_to_string("fixtures/alias/data.txt").unwrap(); }"#,
    )
    .unwrap();
    fs::write(app.join(".gitignore"), "/fixtures/alias/\n").unwrap();
    commit_changes(dir);
    fs::write(actual.join("data.txt"), "after").unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");
    create_directory_link(&actual, &app.join("fixtures").join("alias"));
    for _ in 0..2 {
        assert_eq!(workspace_test_command(dir), "<AGGREGATE>");
    }
}

#[test]
fn test_inferred_workspace_test_tracks_runtime_fixture_reads() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    fs::create_dir_all(app.join("fixtures")).unwrap();
    let fixture = app.join("fixtures/example.txt");
    fs::write(&fixture, "initial").unwrap();
    fs::write(
        app.join("src/main.rs"),
        r#"fn main() {}
#[test]
fn reads_fixture() {
    std::fs::read_to_string("fixtures/example.txt").unwrap();
}"#,
    )
    .unwrap();
    commit_changes(dir);
    fs::write(fixture, "changed").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a"
    );
}

#[test]
fn test_inferred_workspace_test_keeps_test_inputs_out_of_normal_builds() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let src = dir.join("crates/lib-a/src");
    let lib = src.join("lib.rs");
    let mut text = fs::read_to_string(&lib).unwrap();
    text.push_str("\n#[cfg(test)] mod tests;\n");
    fs::write(lib, text).unwrap();
    fs::write(src.join("tests.rs"), "#[test] fn example() {}\n").unwrap();
    let tests = dir.join("crates/lib-a/tests");
    fs::create_dir(&tests).unwrap();
    fs::write(tests.join("other.rs"), "#[test] fn other() {}\n").unwrap();
    commit_changes(dir);

    fs::write(src.join("tests.rs"), "#[test] fn changed() {}\n").unwrap();
    let task = workspace_test_task(dir);
    // A single Cargo command cannot combine --lib and --doc. Shards can.
    assert_eq!(
        task["command"],
        "cargo test --workspace --locked --exclude app"
    );
    assert_eq!(
        task["resolvedTaskDefinition"]["cargoTestLibraries"],
        serde_json::json!({"lib-a": {"doctests": true}})
    );

    fs::write(tests.join("other.rs"), "#[test] fn changed_too() {}\n").unwrap();
    let task = workspace_test_task(dir);
    assert!(
        task["resolvedTaskDefinition"]
            .get("cargoTestLibraries")
            .is_none()
    );
    assert!(
        task["resolvedTaskDefinition"]
            .get("cargoTestBinaries")
            .is_none()
    );
}

#[test]
fn test_inferred_workspace_test_runs_only_the_library_without_doctests() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let lib = dir.join("crates/lib-a");
    let manifest = lib.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[lib]\ndoctest = false\n");
    fs::write(manifest, text).unwrap();
    let source = lib.join("src/lib.rs");
    let mut text = fs::read_to_string(&source).unwrap();
    text.push_str("\n#[cfg(test)] mod tests { #[test] fn before() {} }\n");
    fs::write(&source, &text).unwrap();
    fs::create_dir(lib.join("tests")).unwrap();
    fs::write(lib.join("tests/other.rs"), "#[test] fn other() {}\n").unwrap();
    commit_changes(dir);

    fs::write(&source, text.replace("before", "after")).unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude app --lib"
    );

    fs::write(source, text.replace("hello", "goodbye")).unwrap();
    let task = workspace_test_task(dir);
    assert_eq!(task["command"], "<AGGREGATE>");
    assert_eq!(
        task["dependencies"],
        serde_json::json!([
            "acme#test:bin:app",
            "acme#test:integration:other",
            "acme#test:lib"
        ])
    );
}

#[test]
fn test_inferred_workspace_test_runs_only_callers_of_a_changed_function() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    fs::remove_file(app.join("src/main.rs")).unwrap();
    let manifest = app.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[lib]\ndoctest = false\n");
    fs::write(manifest, text).unwrap();
    let lib = app.join("src/lib.rs");
    let source = r#"pub fn tax() -> u32 { 2 }
pub fn postage() -> u32 { 5 }

#[cfg(test)]
mod tests {
    fn total() -> u32 { super::tax() }
    #[test] fn shipping() { super::postage(); }
    #[test] fn shipping_tax() { super::tax(); }
    #[test] fn invoice() { total(); }
}
"#;
    // Same working tree, different bases: only the selected tests change.
    fs::write(&lib, source.replace("{ 5 }", "{ 4 }")).unwrap();
    commit_changes(dir);
    fs::write(&lib, source.replace("{ 2 }", "{ 1 }")).unwrap();
    commit_changes(dir);
    fs::write(&lib, source).unwrap();

    let task = workspace_test_task(dir);
    assert!(
        task["command"]
            .as_str()
            .unwrap()
            .ends_with(" -- --exact --skip=tests::shipping"),
        "{task}"
    );
    assert_eq!(
        task["resolvedTaskDefinition"]["cargoTestSkipExact"],
        serde_json::json!(["tests::shipping"])
    );
    #[cfg(not(windows))]
    {
        let trace = inferred_test_run_with_env(
            dir,
            &[
                "trace",
                "affected",
                "--base",
                "HEAD",
                "--tests",
                "cargo-test",
                "--json",
            ],
            &[("TURBO_EXPERIMENTAL_TRACE", "1")],
        );
        assert_command_success(&trace, "trace changed function");
        let json: serde_json::Value = serde_json::from_slice(&trace.stdout).unwrap();
        let items = json["affectedTests"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{json}");
        assert_eq!(items[0]["path"], "crates/app/src/lib.rs");
        assert_eq!(
            items[0]["functions"],
            serde_json::json!(["tests::invoice", "tests::shipping_tax"])
        );
    }

    let other = &[("TURBO_SCM_BASE", "HEAD^")];
    let dry = inferred_test_run_with_env(dir, &["run", "acme#test", "--dry=json"], other);
    assert_command_success(&dry, "dry run for postage edit");
    let json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    let postage = &json["tasks"][0];
    assert_eq!(postage["taskId"], "acme#test");
    assert_eq!(
        postage["resolvedTaskDefinition"]["cargoTestSkipExact"],
        serde_json::json!(["tests::invoice", "tests::shipping_tax"])
    );
    assert_ne!(postage["hash"], task["hash"]);

    let args = &["run", "acme#test"];
    let pass = inferred_test_run_with_env(dir, args, other);
    assert_command_success(&pass, "only shipping runs for the postage edit");
    assert!(String::from_utf8_lossy(&pass.stdout).contains("test tests::shipping ... ok"));
    let selected = inferred_test_run(dir, args);
    assert_command_success(&selected, "only tax callers run for the tax edit");
    let log = String::from_utf8_lossy(&selected.stdout);
    assert!(
        log.contains("test tests::shipping_tax ... ok"),
        "{selected:?}"
    );
    assert!(log.contains("test tests::invoice ... ok"), "{selected:?}");
    assert!(!log.contains("test tests::shipping ..."), "{selected:?}");
}

#[test]
fn rust_dispatch_across_modules_and_crates_matches_full_cargo() {
    let tmp = cargo_tempdir();
    let dir = tmp.path();
    setup_cargo_pure_workspace(dir);
    let manifest = dir.join("crates/app/Cargo.toml");
    let cargo = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        cargo.replace("lib-a = {", "backend = { package = 'lib-a',"),
    )
    .unwrap();
    let lib = dir.join("crates/lib-a/src");
    fs::write(
        lib.join("lib.rs"),
        r#"pub mod api;
pub mod providers;
use api::{Storage, Audit};
use providers::{Postgres, Redis};
pub fn persist<T: Storage>(db: T) -> u32 { db.save() }
pub fn inspect<T: Audit>(db: T) -> u32 { db.audit() }
#[test] fn shared() { assert_eq!(persist(Postgres), 1); }
#[test] fn local_redis() { assert_eq!(persist(Redis), 2); }
"#,
    )
    .unwrap();
    fs::write(
        lib.join("api.rs"),
        "pub trait Storage { fn save(&self) -> u32; }\npub trait Audit { fn audit(&self) -> u32; \
         }\n",
    )
    .unwrap();
    let providers = lib.join("providers.rs");
    let original = r#"use crate::api::{Storage, Audit};
pub struct Postgres;
pub struct Redis;
impl Storage for Postgres { fn save(&self) -> u32 { 1 } }
impl Storage for Redis { fn save(&self) -> u32 { 2 } }
impl Audit for Postgres { fn audit(&self) -> u32 { self.save() } }
impl Audit for Redis { fn audit(&self) -> u32 { 3 } }
"#;
    fs::write(&providers, original).unwrap();
    let app = dir.join("crates/app/src");
    fs::write(
        app.join("main.rs"),
        "fn main() {}\n#[cfg(test)] mod checks;\n",
    )
    .unwrap();
    fs::write(
        app.join("checks.rs"),
        r#"use backend::{inspect, persist};
use backend::api::Storage;
use backend::providers::{Postgres as Pg, Redis};
#[test] fn via_storage() { assert_eq!(persist(Pg), 1); }
#[test] fn via_audit() { assert_eq!(inspect(Pg), 1); }
#[test] fn redis() { assert_eq!(inspect(Redis), 3); }
#[test] fn unknown() {
    let redis = std::env::var_os("REDIS_TEST").is_some();
    let db: &dyn Storage = if redis { &Redis } else { &Pg };
    assert_eq!(db.save(), if redis { 2 } else { 1 });
}
"#,
    )
    .unwrap();
    commit_changes(dir);
    for (value, redis, expected) in [
        (
            1,
            false,
            vec![
                "shared",
                "checks::via_storage",
                "checks::via_audit",
                "checks::unknown",
            ],
        ),
        (2, false, vec!["local_redis"]),
        (2, true, vec!["local_redis", "checks::unknown"]),
        (3, false, vec!["checks::redis"]),
    ] {
        fs::write(
            &providers,
            original.replace(&format!("{{ {value} }}"), "{ 0 }"),
        )
        .unwrap();
        let task = workspace_test_task(dir);
        #[cfg(not(windows))]
        if value == 1 {
            let report = inferred_test_run_with_env(
                dir,
                &[
                    "trace",
                    "affected",
                    "--base",
                    "HEAD",
                    "--tests",
                    "cargo-test",
                    "--json",
                ],
                &[("TURBO_EXPERIMENTAL_TRACE", "1")],
            );
            assert_command_success(&report, "cross-crate trace");
            let json: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
            let items = json["affectedTests"]["items"].as_array().unwrap();
            let app = items
                .iter()
                .find(|i| i["path"] == "crates/app/src/main.rs")
                .unwrap();
            assert_eq!(
                app["functions"],
                serde_json::json!([
                    "checks::unknown",
                    "checks::via_audit",
                    "checks::via_storage"
                ]),
                "{items:?}"
            );
        }
        // Apply the exact skips to both harnesses with --no-fail-fast so
        // a failure in the first binary cannot hide a missed second failure.
        let skips = task["resolvedTaskDefinition"]["cargoTestSkipExact"]
            .as_array()
            .expect("expected function selection");
        let run = |narrow: bool| {
            let mut cargo = std::process::Command::new("cargo");
            cargo
                .current_dir(dir)
                .env_remove("REDIS_TEST")
                .env("RUSTUP_TOOLCHAIN", active_rustup_toolchain().unwrap())
                .args(["test", "--locked", "--workspace", "--no-fail-fast"]);
            if redis {
                cargo.env("REDIS_TEST", "1");
            }
            if narrow {
                cargo.args(["--", "--exact"]).args(
                    skips
                        .iter()
                        .map(|s| format!("--skip={}", s.as_str().unwrap())),
                );
            }
            cargo.output().unwrap()
        };
        let selected = run(true);
        let full = run(false);
        let selected_log = String::from_utf8_lossy(&selected.stdout);
        let full_log = String::from_utf8_lossy(&full.stdout);
        for test in [
            "shared",
            "local_redis",
            "checks::via_storage",
            "checks::via_audit",
            "checks::redis",
            "checks::unknown",
        ] {
            let line = format!("test {test} ...");
            assert!(full_log.contains(&line), "{full:?}");
            assert_eq!(
                full_log.contains(&format!("{line} FAILED")),
                expected.contains(&test),
                "{full:?}"
            );
            assert_eq!(
                selected_log.contains(&format!("{line} FAILED")),
                expected.contains(&test),
                "{selected:?}"
            );
            assert_eq!(
                selected_log.contains(&line),
                expected.contains(&test) || test == "checks::unknown",
                "{selected:?}"
            );
        }
    }
}

#[test]
fn rust_dispatch_tracks_constructor_inputs_and_factory_returns() {
    let tmp = cargo_tempdir();
    let dir = tmp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app/src");
    fs::remove_file(app.join("main.rs")).unwrap();
    let file = app.join("lib.rs");
    let original = r#"trait Score { fn score(&self) -> i32; }
struct Named { value: i32 }
struct Tuple(i32);
impl Named { fn new(value:i32) -> Self { Self { value } } }
impl Tuple { fn new(value:i32) -> Self { Self(value) } }
impl Score for Named { fn score(&self) -> i32 { self.value } }
impl Score for Tuple { fn score(&self) -> i32 { self.0 } }
fn make() -> impl Score { let row = Tuple::new(7); row }
#[test] fn named() { assert_eq!(Named::new(7).score(), 7); }
#[test] fn factory() { assert_eq!(make().score(), 7); }
#[test] fn nested() { assert_eq!(Tuple(Named { value: 7 }.score()).score(), 7); }
"#;
    fs::write(&file, original).unwrap();
    commit_changes(dir);
    for (body, expected, filtered) in [
        ("self.value", "named", "factory"),
        ("self.0", "factory", "named"),
    ] {
        fs::write(&file, original.replace(body, "0")).unwrap();
        let selected = inferred_test_run(dir, &["run", "acme#test", "--force"]);
        let full = std::process::Command::new("cargo")
            .current_dir(dir)
            .env("RUSTUP_TOOLCHAIN", active_rustup_toolchain().unwrap())
            .args(["test", "--locked", "-p", "app", "--lib"])
            .output()
            .unwrap();
        for run in [&selected, &full] {
            let log = String::from_utf8_lossy(&run.stdout);
            assert!(
                log.contains(&format!("test {expected} ... FAILED")),
                "{run:?}"
            );
            assert!(log.contains("test nested ... FAILED"), "{run:?}");
        }
        assert!(
            String::from_utf8_lossy(&full.stdout).contains(&format!("test {filtered} ... ok")),
            "{full:?}"
        );
        assert!(
            !String::from_utf8_lossy(&selected.stdout).contains(&format!("test {filtered} ...")),
            "{selected:?}"
        );
    }
}

#[test]
fn rust_dispatch_follows_the_concrete_receiver_through_a_generic_helper() {
    let tmp = cargo_tempdir();
    let dir = tmp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app/src");
    fs::remove_file(app.join("main.rs")).unwrap();
    let file = app.join("lib.rs");
    let original = r#"trait Storage { fn save(&self) -> u32; }
struct Postgres;
struct Redis;
impl Storage for Postgres { fn save(&self) -> u32 { 1 } }
impl Storage for Redis { fn save(&self) -> u32 { 2 } }
fn persist<S: Storage>(store: S) -> u32 { store.save() }
fn dynamic(store: &dyn Storage) -> u32 { store.save() }
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn direct_pg() { assert_eq!(Postgres.save(), 1); }
    #[test] fn direct_redis() { assert_eq!(Redis.save(), 2); }
    #[test] fn generic_pg() { assert_eq!(persist(Postgres), 1); }
    #[test] fn generic_redis() { assert_eq!(persist(Redis), 2); }
    #[test] fn dyn_pg() { assert_eq!(dynamic(&Postgres), 1); }
    #[test] fn dyn_redis() { assert_eq!(dynamic(&Redis), 2); }
}
"#;
    fs::write(&file, original).unwrap();
    commit_changes(dir);
    for (value, changed, other) in [(1, "pg", "redis"), (2, "redis", "pg")] {
        fs::write(&file, original.replace(&format!("{{ {value} }}"), "{ 0 }")).unwrap();
        let selected = inferred_test_run(dir, &["run", "acme#test", "--force"]);
        let full = std::process::Command::new("cargo")
            .current_dir(dir)
            .env("RUSTUP_TOOLCHAIN", active_rustup_toolchain().unwrap())
            .args(["test", "--locked", "-p", "app", "--lib"])
            .output()
            .unwrap();
        for run in [&selected, &full] {
            assert!(!run.status.success());
            let log = String::from_utf8_lossy(&run.stdout);
            for mode in ["direct", "generic", "dyn"] {
                assert!(
                    log.contains(&format!("test tests::{mode}_{changed} ... FAILED")),
                    "{run:?}"
                );
            }
        }
        let log = String::from_utf8_lossy(&selected.stdout);
        assert!(log.contains("3 filtered out"), "{selected:?}");
        assert!(!log.contains(&format!("test tests::generic_{other} ...")));
        assert!(String::from_utf8_lossy(&full.stdout).contains("3 passed"));
    }
}

#[test]
fn rust_function_selection_matches_full_cargo_for_fixture_and_source_reads() {
    let tmp = cargo_tempdir();
    let dir = tmp.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    fs::create_dir_all(app.join("tests")).unwrap();
    fs::write(app.join("fixture.txt"), "data").unwrap();
    let file = app.join("tests/reads.rs");
    let original = r#"
#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn reads_fixture() {
    use std::string::String;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "data");
}
#[test] fn reads_source() {
    // Resolving one fixture must not clear the second read in this test.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    assert_eq!(std::fs::read_to_string(&fixture).unwrap(), "data");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&["2,", " 1"].concat()));
}
#[test] fn dynamic() {
    let name = ["tests", "reads.rs"].join("/");
    let text = std::fs::read_to_string(name).unwrap();
    assert!(!text.contains(&["2,", " 1"].concat()));
}
#[test] fn unrelated() {}
"#;
    fs::write(&file, original).unwrap();
    commit_changes(dir);
    fs::write(&file, original.replace("1, 1", "2, 1")).unwrap();
    let selected = inferred_test_run(dir, &["run", "acme#test", "--force"]);
    let full = std::process::Command::new("cargo")
        .current_dir(dir)
        .env("RUSTUP_TOOLCHAIN", active_rustup_toolchain().unwrap())
        .args(["test", "--locked", "--test", "reads"])
        .output()
        .unwrap();
    for run in [&selected, &full] {
        assert!(!run.status.success());
        let log = String::from_utf8_lossy(&run.stdout);
        for name in ["edited", "reads_source", "dynamic"] {
            assert!(log.contains(&format!("test {name} ... FAILED")), "{run:?}");
        }
    }
    let log = String::from_utf8_lossy(&selected.stdout);
    assert!(log.contains("2 filtered out"), "{selected:?}");
    assert!(
        String::from_utf8_lossy(&full.stdout).contains("2 passed"),
        "{full:?}"
    );
}

#[test]
fn test_inferred_workspace_test_runs_only_selected_integration_binaries() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let tests = dir.join("crates/app/tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(tests.join("selected.rs"), "#[test] fn before() {}").unwrap();
    fs::write(
        tests.join("unrelated.rs"),
        "#[test] fn unrelated() { panic!() }",
    )
    .unwrap();
    commit_changes(dir);
    fs::write(
        tests.join("selected.rs"),
        r#"#[test] fn after() { println!("selected ran"); }"#,
    )
    .unwrap();
    let task = workspace_test_task(dir);
    assert_eq!(
        task["command"],
        "cargo test --workspace --locked --exclude lib-a --test selected"
    );
    assert_eq!(
        task["resolvedTaskDefinition"]["cargoTestBinaries"],
        serde_json::json!({"app": ["selected"]})
    );
    assert_eq!(task["dependencies"], serde_json::json!([]));
    let graph = inferred_test_run(dir, &["run", "acme#test", "acme#test:doc", "--dry=json"]);
    assert_command_success(&graph, "narrow with an explicit doctest sibling");
    let json: serde_json::Value = serde_json::from_slice(&graph.stdout).unwrap();
    let ids: Vec<_> = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["acme#test", "acme#test:doc"]);
    let run = inferred_test_run(dir, &["run", "test", "--force"]);
    assert_command_success(&run, "execute only affected workspace tests");
    let output = inferred_test_run(dir, &["run", "acme#test", "--", "--nocapture"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("selected ran"),
        "{output:?}"
    );

    // A library root also selects its doctests. Cargo drops them under --test.
    fs::write(
        dir.join("crates/lib-a/src/lib.rs"),
        "pub fn greeting() {}\n",
    )
    .unwrap();
    let task = workspace_test_task(dir);
    assert_eq!(task["command"], "<AGGREGATE>");
    assert_eq!(
        task["dependencies"],
        serde_json::json!([
            "acme#test:bin:app",
            "acme#test:doc",
            "acme#test:integration",
            "acme#test:lib"
        ])
    );
}

#[test]
fn test_inferred_workspace_test_scopes_a_member_manifest_edit() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let manifest = dir.join("crates/app/Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[features]\ndefault = ['extra']\nextra = []\n");
    fs::write(manifest, text).unwrap();

    let command = workspace_test_command(dir);
    assert!(command.contains("--exclude lib-a"), "{command}");
    assert!(command.contains("app/extra"), "{command}");
}

#[test]
fn test_inferred_workspace_test_keeps_features_enabled_by_an_excluded_member() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let lib = dir.join("crates/lib-a");
    let manifest = lib.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[features]\nextra = []\n");
    fs::write(manifest, text).unwrap();
    let app = dir.join("crates/app/Cargo.toml");
    let text = fs::read_to_string(&app).unwrap();
    fs::write(
        app,
        text.replace(
            r#"path = "../lib-a""#,
            r#"path = "../lib-a", features = ["extra"]"#,
        ),
    )
    .unwrap();
    fs::create_dir_all(lib.join("tests")).unwrap();
    let test = lib.join("tests/feature.rs");
    fs::write(&test, "#[test] fn before() {}\n").unwrap();
    commit_changes(dir);
    fs::write(
        test,
        r#"#[cfg(feature = "extra")] #[test] fn gated() { println!("gated ran"); }"#,
    )
    .unwrap();

    let output = inferred_test_run(dir, &["run", "acme#test", "--", "--nocapture"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("gated ran"),
        "{output:?}"
    );
    let command = workspace_test_command(dir);
    assert!(command.contains("--exclude app"), "{command}");
    assert!(command.contains("--test feature"), "{command}");
}

#[test]
fn test_inferred_workspace_test_uses_cargos_active_targets() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let lib = dir.join("crates/lib-a");
    let manifest = lib.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str(
        "\n[features]\nextra = []\n[[test]]\nname = 'optional'\npath = \
         'checks/custom.rs'\nrequired-features = ['extra']\n",
    );
    fs::write(&manifest, &text).unwrap();
    fs::create_dir_all(lib.join("checks")).unwrap();
    let target = lib.join("checks/custom.rs");
    fs::write(&target, "#[test] fn check() {}\n").unwrap();
    commit_changes(dir);
    fs::write(&target, "#[test] fn changed() {}\n").unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");

    // Only app enables this feature. Excluding it before passing --test
    // would make Cargo reject the target selected by the workspace graph.
    let app = dir.join("crates/app/Cargo.toml");
    let text = fs::read_to_string(&app).unwrap();
    fs::write(
        app,
        text.replace(
            r#"path = "../lib-a""#,
            r#"path = "../lib-a", features = ["extra"]"#,
        ),
    )
    .unwrap();
    commit_changes(dir);
    fs::write(
        target,
        r#"#[test] fn check() { println!("optional ran"); }"#,
    )
    .unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked"
    );
    let output = inferred_test_run(dir, &["run", "acme#test", "--", "--nocapture"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("optional ran"),
        "{output:?}"
    );
}

#[test]
fn test_inferred_workspace_test_distinguishes_fixture_crates_from_member_targets() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    let app = dir.join("crates/app");
    let fixture = app.join("fixtures/demo");
    fs::create_dir_all(fixture.join("src")).unwrap();
    fs::write(
        fixture.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'demo'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let main = fixture.join("src/main.rs");
    fs::write(&main, "fn main() {}\n").unwrap();
    commit_changes(dir);

    // `cargo test --workspace` does not run the nested workspace's binary.
    fs::write(&main, "fn main() { println!(\"demo\"); }\n").unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");

    let source = app.join("src/main.rs");
    let original = fs::read_to_string(&source).unwrap();
    fs::write(
        &source,
        "fn main() { let _ = include_str!(\"../fixtures/demo/src/main.rs\"); }\n",
    )
    .unwrap();
    commit_changes(dir);
    fs::write(&main, "fn main() {}\n").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a"
    );
    fs::write(source, original).unwrap();

    let manifest = app.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[[test]]\nname = 'demo'\npath = 'fixtures/demo/src/main.rs'\n");
    fs::write(manifest, text).unwrap();
    commit_changes(dir);
    fs::write(&main, "#[test] fn demo() {}\n").unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a --test demo"
    );
}

#[cfg(not(windows))]
#[test]
fn test_inferred_workspace_test_transports_the_trace_graph_through_the_run_cache() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    commit_changes(dir);
    fs::write(
        dir.join("crates/lib-a/src/lib.rs"),
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    )
    .unwrap();
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let toolchain = active_rustup_toolchain().expect("test toolchain is managed by rustup");
    let cache = tempfile::tempdir().unwrap();
    let cache_dir = cache.path().join("cache");
    let args = [
        "run",
        "acme#test",
        "--dry-run=json",
        "--cache-dir",
        cache_dir.to_str().unwrap(),
    ];
    let env = [
        ("TURBO_SCM_BASE", "HEAD"),
        ("RUSTUP_TOOLCHAIN", &toolchain),
        ("CI", "1"),
    ];

    let first = run_turbo_with_env(&dir, &args, &env);
    assert!(first.status.success(), "dry run failed: {first:?}");
    let first_err = String::from_utf8_lossy(&first.stderr);
    assert!(
        first_err.contains("put the graph of"),
        "turbo run did not save the trace graph through its cache: {first_err}"
    );
    let artifacts = |dir: &Path| -> Vec<String> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|name| name.ends_with(".tar.zst"))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(artifacts(&cache_dir).len(), 1);
    let task_command = |output: &std::process::Output| -> String {
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["taskId"] == "acme#test")
            .unwrap()["command"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first_command = task_command(&first);

    fs::remove_dir_all(dir.join(".turbo/trace")).unwrap();
    let second = run_turbo_with_env(&dir, &args, &env);
    assert!(second.status.success(), "dry run failed: {second:?}");
    let second_err = String::from_utf8_lossy(&second.stderr);
    assert!(
        second_err.contains("restored the graph of"),
        "turbo run did not restore the trace graph through its cache: {second_err}"
    );
    assert_eq!(task_command(&second), first_command);
}

#[test]
fn test_inferred_workspace_test_runs_the_affected_crates() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    setup_cargo_pure_workspace(dir);
    fs::create_dir_all(dir.join("crates/other/src")).unwrap();
    fs::write(
        dir.join("crates/other/Cargo.toml"),
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dir.join("crates/other/src/lib.rs"), "pub fn other() {}\n").unwrap();
    let mut lock = fs::read_to_string(dir.join("Cargo.lock")).unwrap();
    lock.push_str("\n[[package]]\nname = \"other\"\nversion = \"0.1.0\"\n");
    fs::write(dir.join("Cargo.lock"), lock).unwrap();
    commit_changes(dir);

    assert_eq!(workspace_test_command(dir), "<AGGREGATE>");

    fs::write(
        dir.join("crates/lib-a/src/lib.rs"),
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    )
    .unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude other"
    );
    let output = inferred_test_run(dir, &["run", "acme#test", "--", "--nocapture"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "test failed: {combined}");
    let combined = combined.replace('\\', "/");
    assert!(
        combined.contains("affected tests: acme#test runs the tests of 2 of 3 crates"),
        "the narrowing is reported: {combined}"
    );
    assert!(
        combined.contains("deps/lib_a-") && combined.contains("deps/app-"),
        "the affected crates are tested: {combined}"
    );
    assert!(
        !combined.contains("deps/other-"),
        "an unaffected crate is not tested: {combined}"
    );
    crate::common::git(dir, &["checkout", "--", "crates/lib-a/src/lib.rs"]);

    fs::write(
        dir.join("crates/app/src/main.rs"),
        "fn main() {\n    println!(\"{}!\", lib_a::greeting());\n}\n",
    )
    .unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude lib-a --exclude other"
    );
    crate::common::git(dir, &["checkout", "--", "crates/app/src/main.rs"]);

    fs::write(dir.join("NOTES.md"), "Notes.\n").unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");

    fs::write(
        dir.join("turbo.json"),
        r#"{
  "futureFlags": {
    "experimentalCargoWorkspaces": true,
    "experimentalTaskCommand": true
  },
  "tasks": {
    "acme#test": {
      "command": ["cargo", "test", "--workspace"]
    }
  }
}
"#,
    )
    .unwrap();
    assert_eq!(workspace_test_command(dir), "cargo test --workspace");
}

fn mixed_lockfile_package_lock(left_pad_version: &str) -> String {
    format!(
        r#"{{
  "name": "cargo-monorepo",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {{
    "": {{
      "name": "cargo-monorepo",
      "workspaces": ["packages/**"]
    }},
    "node_modules/js-pkg": {{
      "resolved": "packages/js-pkg",
      "link": true
    }},
    "node_modules/left-pad": {{
      "version": "{left_pad_version}",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-{left_pad_version}.tgz",
      "integrity": "sha512-left-pad-{left_pad_version}"
    }},
    "packages/js-pkg": {{
      "name": "js-pkg",
      "version": "1.0.0",
      "dependencies": {{
        "left-pad": "^1.0.0"
      }}
    }}
  }}
}}
"#
    )
}

fn mixed_lockfile_cargo_lock(reg_a_version: &str) -> String {
    format!(
        r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "lib-a",
 "reg-a",
]

[[package]]
name = "lib-a"
version = "0.1.0"
dependencies = [
 "lib-a-test-util",
]

[[package]]
name = "lib-a-test-util"
version = "0.1.0"
dependencies = [
 "lib-a",
]

[[package]]
name = "reg-a"
version = "{reg_a_version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
"#
    )
}

fn setup_mixed_lockfile_monorepo(dir: &Path, affected_using_task_inputs: bool, vendor: &Path) {
    use serde_json::json;

    setup_cargo_monorepo(dir);

    let js_manifest = dir.join("packages/js-pkg/package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&js_manifest).unwrap()).unwrap();
    manifest["dependencies"] = json!({"left-pad": "^1.0.0"});
    fs::write(&js_manifest, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    fs::write(
        dir.join("package-lock.json"),
        mixed_lockfile_package_lock("1.0.0"),
    )
    .unwrap();

    let app_manifest = dir.join("crates/app/Cargo.toml");
    let contents = fs::read_to_string(&app_manifest)
        .unwrap()
        .replace("[dependencies]\n", "[dependencies]\nreg-a = \"1\"\n");
    fs::write(&app_manifest, contents).unwrap();
    fs::write(dir.join("Cargo.lock"), mixed_lockfile_cargo_lock("1.0.0")).unwrap();

    fs::write(
        dir.join("turbo.json"),
        json!({
            "futureFlags": {
                "experimentalCargoWorkspaces": true,
                "affectedUsingTaskInputs": affected_using_task_inputs
            },
            "tasks": { "build": {} }
        })
        .to_string(),
    )
    .unwrap();
    commit_changes(dir);

    for version in ["1.0.0", "1.0.1"] {
        let crate_dir = vendor.join(format!("reg-a-{version}"));
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[package]\nname = \"reg-a\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(
            crate_dir.join("src/lib.rs"),
            format!("pub fn version() -> &'static str {{ \"{version}\" }}\n"),
        )
        .unwrap();
        fs::write(
            crate_dir.join(".cargo-checksum.json"),
            r#"{"files":{},"package":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
        )
        .unwrap();
    }
    let cargo_home = dir.join(".test-home/.cargo");
    fs::create_dir_all(&cargo_home).unwrap();
    let vendor_path = serde_json::to_string(vendor.to_str().unwrap()).unwrap();
    fs::write(
        cargo_home.join("config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \
             \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = {vendor_path}\n"
        ),
    )
    .unwrap();
}

fn affected_build_packages(dir: &Path) -> std::collections::BTreeSet<String> {
    let output = run_turbo_with_env(
        dir,
        &["run", "build", "--affected", "--dry=json"],
        &[("TURBO_SCM_BASE", "HEAD")],
    );
    assert_command_success(&output, "affected dry run");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|task| task["taskId"].as_str())
        .map(|task_id| task_id.split('#').next().unwrap().to_string())
        .collect()
}

#[test]
fn test_affected_combines_simultaneous_javascript_and_cargo_lockfile_changes() {
    use std::collections::BTreeSet;

    for affected_using_task_inputs in [false, true] {
        let tempdir = cargo_tempdir();
        let dir = tempdir.path();
        let vendor = cargo_tempdir();
        setup_mixed_lockfile_monorepo(dir, affected_using_task_inputs, vendor.path());

        let js_lock = dir.join("package-lock.json");
        let cargo_lock = dir.join("Cargo.lock");
        let base_js = mixed_lockfile_package_lock("1.0.0");
        let base_cargo = mixed_lockfile_cargo_lock("1.0.0");
        let bumped_js = mixed_lockfile_package_lock("1.0.1");
        let bumped_cargo = mixed_lockfile_cargo_lock("1.0.1");

        fs::write(&js_lock, &bumped_js).unwrap();
        let js_only = affected_build_packages(dir);
        fs::write(&js_lock, &base_js).unwrap();

        fs::write(&cargo_lock, &bumped_cargo).unwrap();
        let cargo_only = affected_build_packages(dir);
        fs::write(&cargo_lock, &base_cargo).unwrap();

        fs::write(&js_lock, &bumped_js).unwrap();
        fs::write(&cargo_lock, &bumped_cargo).unwrap();
        let combined = affected_build_packages(dir);
        fs::write(&js_lock, &base_js).unwrap();
        fs::write(&cargo_lock, &base_cargo).unwrap();

        let context = format!(
            "affectedUsingTaskInputs={affected_using_task_inputs}: js={js_only:?}, \
             cargo={cargo_only:?}, combined={combined:?}"
        );
        assert_eq!(
            js_only,
            BTreeSet::from(["js-pkg".to_string()]),
            "the JavaScript lockfile change reaches only js-pkg: {context}"
        );
        assert_eq!(
            cargo_only,
            BTreeSet::from(["app".to_string()]),
            "the Cargo lockfile change reaches only app: {context}"
        );
        let union: BTreeSet<_> = js_only.union(&cargo_only).cloned().collect();
        assert_eq!(combined, union, "combined range is the union: {context}");
    }
}

#[test]
fn test_inferred_workspace_test_and_query_prevent_silent_feature_loss() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    fs::create_dir_all(dir.join("crates/common/src")).unwrap();
    fs::create_dir_all(dir.join("crates/client/src")).unwrap();
    fs::create_dir_all(dir.join("crates/provider/src")).unwrap();
    fs::write(dir.join(".gitignore"), "/target\n.turbo\n.test-home\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/common\", \"crates/client\", \
         \"crates/provider\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{"tags":["ci"]}}
    }"#,
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/Cargo.toml"),
        "[package]\nname = \"common\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[features]\nextra = []\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/src/lib.rs"),
        "pub fn scale() -> i32 {\n    if cfg!(feature = \"extra\") { 2 } else { 1 }\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/client/Cargo.toml"),
        "[package]\nname = \"client\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\ncommon = { path = \"../common\" }\n",
    )
    .unwrap();
    let good_client = "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn \
                       double_scales() { assert_eq!(double(3), 3 * common::scale()); }\n";
    let bad_client = "pub fn double(x: i32) -> i32 { x }\n#[test] fn double_scales() { \
                      assert_eq!(double(3), 3 * common::scale()); }\n";
    fs::write(dir.join("crates/client/src/lib.rs"), good_client).unwrap();
    fs::write(
        dir.join("crates/provider/Cargo.toml"),
        "[package]\nname = \"provider\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ncommon = { path = \"../common\", features = [\"extra\"] \
         }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/provider/src/lib.rs"),
        "#[test] fn provider_ok() { assert!(common::scale() >= 1); }\n",
    )
    .unwrap();
    let lock = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&lock, "generate canary lockfile");
    setup::setup_git(dir).unwrap();

    let query_affected = || {
        let out = inferred_test_run(
            dir,
            &[
                "query",
                r#"query { affectedTasks(base:"HEAD", taskFilter:{has:{field:TAG,value:"ci"}}){withDependencies{items{fullName}}}}"#,
            ],
        );
        assert_command_success(&out, "query affected tasks");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["data"]["affectedTasks"]["withDependencies"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["fullName"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    fs::write(dir.join("crates/client/src/lib.rs"), bad_client).unwrap();
    let canary_command = workspace_test_command(dir);
    assert!(
        !canary_command.contains("--exclude provider"),
        "parity mismatch must not emit --exclude provider: {canary_command}"
    );
    let canary_query = query_affected();
    assert!(
        canary_query.iter().any(|t| t.starts_with("acme#test")),
        "query must keep acme#test affected on canary edit: {canary_query:?}"
    );
    let run_out = inferred_test_run(dir, &["run", "acme#test"]);
    assert!(
        !run_out.status.success(),
        "turbo run acme#test must still detect the failing canary test"
    );

    fs::write(
        dir.join("crates/client/src/lib.rs"),
        format!("// prose\n{good_client}"),
    )
    .unwrap();
    assert_eq!(workspace_test_command(dir), "<OPT OUT>");
    let prose_query = query_affected();
    assert!(
        !prose_query.iter().any(|t| t.starts_with("acme#test")),
        "query must still spare acme#test on prose-only edit: {prose_query:?}"
    );

    fs::write(dir.join("crates/client/src/lib.rs"), good_client).unwrap();
    fs::write(
        dir.join("crates/provider/Cargo.toml"),
        "[package]\nname = \"provider\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ncommon = { path = \"../common\" }\n",
    )
    .unwrap();
    commit_changes(dir);
    fs::write(
        dir.join("crates/client/src/lib.rs"),
        good_client.replace("3", "4"),
    )
    .unwrap();
    assert_eq!(
        workspace_test_command(dir),
        "cargo test --workspace --locked --exclude common --exclude provider"
    );
    let control_query = query_affected();
    assert!(
        control_query.iter().any(|t| t.starts_with("acme#test")),
        "query must keep acme#test affected on control edit: {control_query:?}"
    );
}

#[test]
fn test_separated_cargo_build_preserves_features_and_skips_unrelated_tests() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    fs::create_dir_all(dir.join("crates/common/src")).unwrap();
    fs::create_dir_all(dir.join("crates/mid/src")).unwrap();
    fs::create_dir_all(dir.join("crates/client/src")).unwrap();
    fs::create_dir_all(dir.join("crates/provider/src")).unwrap();
    fs::create_dir_all(dir.join("crates/unrelated/src")).unwrap();
    fs::write(dir.join(".gitignore"), "/target\n.turbo\n.test-home\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/common\", \"crates/mid\", \"crates/client\", \
         \"crates/provider\", \"crates/unrelated\"]\nresolver = \
         \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{}}
    }"#,
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/Cargo.toml"),
        "[package]\nname = \"common\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[features]\nextra = []\nplatform_extra = []\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/src/lib.rs"),
        "pub fn scale() -> i32 {\n    let base = if cfg!(feature = \"extra\") { 2 } else { 1 };\n    \
         let bonus = if cfg!(feature = \"platform_extra\") { 10 } else { 0 };\n    base + bonus\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/mid/Cargo.toml"),
        "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\ncommon = { path = \"../common\" }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/mid/src/lib.rs"),
        "pub fn factor() -> i32 { common::scale() }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/client/Cargo.toml"),
        "[package]\nname = \"client\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nmid = { path = \"../mid\" }\n",
    )
    .unwrap();
    let good_client = "pub fn scaled(x: i32) -> i32 { x * mid::factor() }\n#[test] fn \
                       double_scales() { assert_eq!(scaled(3), 3 * mid::factor()); }\n#[test] fn \
                       client_untouched() { assert_eq!(1 + 1, 2); }\n";
    let bad_client = "pub fn scaled(x: i32) -> i32 { x }\n#[test] fn double_scales() { \
                      assert_eq!(scaled(3), 3 * mid::factor()); }\n#[test] fn client_untouched() \
                      { assert_eq!(1 + 1, 2); }\n";
    fs::write(dir.join("crates/client/src/lib.rs"), good_client).unwrap();
    fs::write(
        dir.join("crates/provider/Cargo.toml"),
        "[package]\nname = \"provider\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ncommon = { path = \"../common\", features = [\"extra\"] \
         }\n\n[target.'cfg(any(unix, windows))'.dependencies]\ncommon = { path = \"../common\", \
         features = [\"platform_extra\"] }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/provider/src/lib.rs"),
        "#[test] fn provider_ok() { assert_eq!(common::scale(), 12); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/unrelated/Cargo.toml"),
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/unrelated/src/lib.rs"),
        "#[test] fn unrelated_sentinel() {\n    std::fs::write(\"unrelated.ran\", \
         \"ran\").unwrap();\n    panic!(\"unrelated test must not execute when safely \
         filtered\");\n}\n",
    )
    .unwrap();

    let lock = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&lock, "generate separated canary lockfile");
    setup::setup_git(dir).unwrap();

    // 1. Failing canary edit in `client`: transitive `extra` + target-specific
    //    `platform_extra` features must stay unified so `double_scales` FAILS,
    //    while `unrelated` must NOT execute.
    fs::write(dir.join("crates/client/src/lib.rs"), bad_client).unwrap();
    let dry_filtered = workspace_test_task(dir);
    let filtered_cmd = dry_filtered["command"].as_str().unwrap();
    assert_eq!(
        filtered_cmd, "cargo test --workspace --locked",
        "full-workspace build plan must not emit --exclude: {filtered_cmd}"
    );
    let filtered_hash = dry_filtered["hash"].as_str().unwrap().to_owned();

    let fail_run = inferred_test_run(dir, &["run", "acme#test"]);
    let fail_stdout = String::from_utf8_lossy(&fail_run.stdout);
    let fail_stderr = String::from_utf8_lossy(&fail_run.stderr);
    assert!(
        !fail_run.status.success(),
        "canary test must fail under separated \
         build\nstdout:\n{fail_stdout}\nstderr:\n{fail_stderr}"
    );
    assert!(
        fail_stdout.contains("test double_scales ... FAILED"),
        "failing canary diagnostic must appear in output\nstdout:\n{fail_stdout}"
    );
    assert!(
        fail_stdout.contains(
            "affected tests: acme#test runs the tests of 1 of 5 crates (full workspace build \
             preserved)"
        ),
        "accepted runtime filter must report selected crate count\nstdout:\n{fail_stdout}"
    );
    assert!(
        !fail_stderr.contains("affected tests: acme#test runs the tests of"),
        "CLI must not prematurely report crate count before executor accepts \
         filter\nstderr:\n{fail_stderr}"
    );
    assert!(
        fail_stdout.contains("turbo: cargo test filter ran 1/5 test binaries (4 skipped"),
        "must report filtered binary counts and build/test timing\nstdout:\n{fail_stdout}"
    );
    assert!(
        !dir.join("crates/unrelated/unrelated.ran").exists(),
        "unrelated test binary must NOT execute on canary edit"
    );

    // 2. Passing edit in `client`: `client` runs and passes, `unrelated` still does
    //    NOT execute, and task cache stores the filtered result.
    let fixed_client = good_client
        .replace("scaled(3)", "scaled(4)")
        .replace("3 * mid", "4 * mid");
    fs::write(dir.join("crates/client/src/lib.rs"), &fixed_client).unwrap();
    let pass_run = inferred_test_run(dir, &["run", "acme#test"]);
    let pass_stdout = String::from_utf8_lossy(&pass_run.stdout);
    let pass_stderr = String::from_utf8_lossy(&pass_run.stderr);
    assert!(
        pass_run.status.success(),
        "fixed canary edit must pass while skipping \
         unrelated\nstdout:\n{pass_stdout}\nstderr:\n{pass_stderr}"
    );
    assert!(
        pass_stdout.contains("test double_scales ... ok"),
        "client test must execute\nstdout:\n{pass_stdout}"
    );
    assert!(
        pass_stdout.contains("turbo: cargo test filter ran 1/5 test binaries (4 skipped"),
        "must report filtered counts and separate timing\nstdout:\n{pass_stdout}"
    );
    assert!(
        !dir.join("crates/unrelated/unrelated.ran").exists(),
        "unrelated test binary must NOT execute on passing edit"
    );

    // 3. Cache identity: unfiltered run must have a distinct hash and MUST NOT hit
    //    the filtered cache entry (it runs `unrelated` and fails).
    let unfiltered_dry = run_turbo(dir, &["run", "acme#test", "--dry=json"]);
    assert_command_success(&unfiltered_dry, "unfiltered dry run");
    let unfiltered_json: serde_json::Value =
        serde_json::from_slice(&unfiltered_dry.stdout).unwrap();
    let unfiltered_hash = unfiltered_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["taskId"] == "acme#test")
        .unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        filtered_hash, unfiltered_hash,
        "filtered and unfiltered runs must have distinct cache hashes"
    );

    let unfiltered_run = run_turbo(dir, &["run", "acme#test"]);
    assert!(
        !unfiltered_run.status.success(),
        "unfiltered run must miss filtered cache and execute unrelated_sentinel"
    );
    assert!(
        dir.join("crates/unrelated/unrelated.ran").exists(),
        "unfiltered run must execute unrelated test binary"
    );
}

#[test]
fn test_separated_cargo_build_filters_mixed_lib_and_integration_targets() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    fs::create_dir_all(dir.join("crates/alpha/src")).unwrap();
    fs::create_dir_all(dir.join("crates/alpha/tests")).unwrap();
    fs::create_dir_all(dir.join("crates/beta/src")).unwrap();
    fs::create_dir_all(dir.join("crates/beta/tests")).unwrap();
    fs::create_dir_all(dir.join("crates/gamma/src")).unwrap();
    fs::write(dir.join(".gitignore"), "/target\n.turbo\n.test-home\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\", \"crates/gamma\"]\nresolver = \
         \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{}}
    }"#,
    )
    .unwrap();
    fs::write(
        dir.join("crates/alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/alpha/src/lib.rs"),
        "pub fn one() -> u32 { 1 }\n#[cfg(test)] mod tests { #[test] fn alpha_unit() { \
         assert_eq!(super::one(), 1); } }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/alpha/tests/alpha_integ.rs"),
        "#[test] fn alpha_integ() { panic!(\"alpha_integ must not execute\"); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/beta/src/lib.rs"),
        "#[test] fn beta_unit() { panic!(\"beta lib must not execute\"); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/beta/tests/beta_keep.rs"),
        "#[test] fn beta_keep() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/beta/tests/beta_skip.rs"),
        "#[test] fn beta_skip() { panic!(\"beta_skip must not execute\"); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/gamma/Cargo.toml"),
        "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/gamma/src/lib.rs"),
        "#[test] fn gamma_unit() { panic!(\"gamma must not execute\"); }\n",
    )
    .unwrap();

    let lock = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&lock, "generate mixed target lockfile");
    setup::setup_git(dir).unwrap();

    // Edit only alpha's library test body AND beta's `beta_keep` integration test.
    fs::write(
        dir.join("crates/alpha/src/lib.rs"),
        "pub fn one() -> u32 { 1 }\n#[cfg(test)] mod tests { #[test] fn alpha_unit() { \
         assert_eq!(super::one() + 0, 1); } }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/beta/tests/beta_keep.rs"),
        "#[test] fn beta_keep() { assert_eq!(2 + 3, 5); }\n",
    )
    .unwrap();

    let run = inferred_test_run(dir, &["run", "acme#test"]);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "mixed lib + integration edit must execute only alpha lib and \
         beta_keep\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("test tests::alpha_unit ... ok")
            && stdout.contains("test beta_keep ... ok"),
        "both selected targets must execute\nstdout:\n{stdout}"
    );
    assert!(
        stdout.contains("affected tests: acme#test runs the tests of 2 of 3 crates"),
        "accepted runtime filter must report selected crate count\nstdout:\n{stdout}"
    );
    assert!(
        !stderr.contains("affected tests: acme#test runs the tests of"),
        "CLI must not prematurely report crate count before executor accepts \
         filter\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("turbo: cargo test filter ran 2/"),
        "only 2 test binaries should execute\nstdout:\n{stdout}"
    );
}

#[test]
fn test_separated_cargo_build_fallback_reports_original_command_and_runs_unselected_tests() {
    let tempdir = cargo_tempdir();
    let dir = tempdir.path();
    for member in ["common", "mid", "client", "provider", "unrelated"] {
        fs::create_dir_all(dir.join("crates").join(member).join("src")).unwrap();
    }
    fs::write(dir.join(".gitignore"), "/target\n.turbo\n.test-home\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/common\", \"crates/mid\", \"crates/client\", \
         \"crates/provider\", \"crates/unrelated\"]\nresolver = \
         \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{
        "futureFlags":{"experimentalCargoWorkspaces":true,"affectedUsingTaskInputs":true},
        "tasks":{"acme#test":{"passThroughEnv":["CARGO_TARGET_DUMMY_RUNNER"]}}
    }"#,
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/Cargo.toml"),
        "[package]\nname = \"common\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[features]\nextra = []\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/common/src/lib.rs"),
        "pub fn scale() -> u32 {\n    let mut v = 1;\n    if cfg!(feature = \"extra\") { v += 1; \
         }\n    v\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/mid/Cargo.toml"),
        "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\ncommon = { path = \"../common\" }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/mid/src/lib.rs"),
        "pub fn scaled(n: u32) -> u32 { n * common::scale() }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/client/Cargo.toml"),
        "[package]\nname = \"client\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nmid = { path = \"../mid\" }\n",
    )
    .unwrap();
    let initial_client = "pub fn value() -> u32 { mid::scaled(2) }\n#[test] fn checks_value() { \
                          assert_eq!(value(), 4); }\n";
    let edited_client = "pub fn value() -> u32 { mid::scaled(3) }\n#[test] fn checks_value() { \
                         assert_eq!(value(), 6); }\n";
    fs::write(dir.join("crates/client/src/lib.rs"), initial_client).unwrap();
    fs::write(
        dir.join("crates/provider/Cargo.toml"),
        "[package]\nname = \"provider\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ncommon = { path = \"../common\", features = [\"extra\"] \
         }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/provider/src/lib.rs"),
        "#[test] fn provider_ok() { assert_eq!(common::scale(), 2); }\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/unrelated/Cargo.toml"),
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/unrelated/src/lib.rs"),
        "#[test] fn unrelated_runs_on_fallback() {\n    std::fs::write(\"unrelated.ran\", \
         \"ran\").unwrap();\n}\n",
    )
    .unwrap();

    let lock = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert_command_success(&lock, "generate fallback canary lockfile");
    setup::setup_git(dir).unwrap();

    // Edit `client` so selection needs a runtime execution filter (full workspace
    // build preserved, 1 of 5 crates selected).
    fs::write(dir.join("crates/client/src/lib.rs"), edited_client).unwrap();

    // Trigger an unsupported executor configuration via `CARGO_TARGET_*_RUNNER`.
    let fallback_run = inferred_test_run_with_env(
        dir,
        &["run", "acme#test"],
        &[("CARGO_TARGET_DUMMY_RUNNER", "true")],
    );
    let stdout = String::from_utf8_lossy(&fallback_run.stdout);
    let stderr = String::from_utf8_lossy(&fallback_run.stderr);
    assert!(
        fallback_run.status.success(),
        "fallback to original Cargo command must succeed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("affected tests: acme#test runs the tests of")
            && !stderr.contains("affected tests: acme#test runs the tests of"),
        "must not claim narrowed crate count when executor falls back to original Cargo \
         command\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(
            "affected tests: acme#test could not apply test execution filter (unsupported Cargo \
             command configuration); running original Cargo command"
        ),
        "must report fallback to original Cargo command\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("turbo: cargo test filter ran"),
        "filtered execution summary must not appear on fallback\nstdout:\n{stdout}"
    );
    assert!(
        dir.join("crates/unrelated/unrelated.ran").exists(),
        "otherwise excluded test must run when executor falls back to original Cargo command"
    );
}
