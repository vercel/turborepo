#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use turborepo_testkit::run_turbo_with_env;

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(
        dir,
        &["-c", "commit.gpgsign=false", "commit", "-qm", message],
    );
}

fn git(dir: &Path, args: &[&str]) {
    turborepo_testkit::git(dir, args).unwrap();
}

const TASK_INPUT_MODES: [(bool, bool); 4] =
    [(false, false), (false, true), (true, false), (true, true)];

fn managed_host_platform() -> Option<(turborepo_setup::lock::Platform, &'static str)> {
    use turborepo_setup::lock::Platform;
    if matches!(
        turborepo_platform::host_libc(),
        Ok(Some(turborepo_platform::Libc::Musl { .. })) | Err(_)
    ) {
        return None;
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some((Platform::MacosArm64, "darwin-arm64")),
        ("macos", "x86_64") => Some((Platform::MacosX64, "darwin-x64")),
        ("linux", "aarch64") => Some((Platform::LinuxArm64Gnu, "linux-arm64")),
        ("linux", "x86_64") => Some((Platform::LinuxX64Gnu, "linux-x64")),
        ("windows", "x86_64") => Some((Platform::WindowsX64, "win-x64")),
        _ => None,
    }
}

fn write_lock(dir: &Path, store: Option<&Path>, revision: char) {
    let Some((platform, spelling)) = managed_host_platform() else {
        fs::write(dir.join("turbo.lock"), format!("resolution-{revision}\n")).unwrap();
        return;
    };
    let prefix = format!("node-v24.0.0-{spelling}");
    let (node_bin, npm_bin, npx_bin, format, extension) = if cfg!(windows) {
        ("node.exe", "npm.cmd", "npx.cmd", "zip", "zip")
    } else {
        ("bin/node", "bin/npm", "bin/npx", "tar-gz", "tar.gz")
    };
    let platform_key = serde_json::to_value(platform).unwrap();
    let lock = serde_json::json!({
        "schemaVersion": 0,
        "tools": {
            "node": {
                "adapter": "node",
                "version": "24.0.0",
                "declarations": [{"file": ".nvmrc", "request": "24.0.0"}],
                "options": {"bundled-npm": ["10.5.0"]},
                "installation": {
                    "kind": "managed",
                    "artifacts": {
                        platform_key.as_str().unwrap(): {
                            "distribution": {
                                "url": format!("https://nodejs.org/dist/v24.0.0/{prefix}.{extension}"),
                                "sha256": revision.to_string().repeat(64),
                                "format": format,
                                "rootPrefix": prefix,
                                "executables": {
                                    "node": node_bin,
                                    "npm": npm_bin,
                                    "npx": npx_bin
                                }
                            }
                        }
                    }
                }
            },
            "npm": {
                "adapter": "npm",
                "version": "10.5.0",
                "declarations": [{"file": "package.json", "field": "/packageManager", "request": "npm@10.5.0"}],
                "installation": {"kind": "bundled", "owner": "node"}
            }
        }
    });
    let lock_bytes = lock.to_string();
    fs::write(dir.join("turbo.lock"), &lock_bytes).unwrap();
    if let Some(store) = store {
        let parsed = turborepo_setup::lock::Lock::parse(lock_bytes.as_bytes()).unwrap();
        let node = turborepo_setup::node_provision::NodePlan::from_lock(&parsed, platform).unwrap();
        turborepo_testkit::setup::install_tools(
            dir,
            store,
            vec![node.inventory_tool().clone()],
            None,
            |tool, tree| {
                for relative in tool.tree_files() {
                    let target = tree.join(relative);
                    fs::create_dir_all(target.parent().unwrap()).map_err(|source| {
                        turborepo_tool_install::Error::Io {
                            operation: "write_lock",
                            source,
                        }
                    })?;
                    fs::write(&target, "#!/bin/sh\nexit 0\n").map_err(|source| {
                        turborepo_tool_install::Error::Io {
                            operation: "write_lock",
                            source,
                        }
                    })?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).map_err(
                            |source| turborepo_tool_install::Error::Io {
                                operation: "write_lock",
                                source,
                            },
                        )?;
                    }
                }
                Ok(())
            },
        );
    }
}

fn fixture(
    dir: &Path,
    store: Option<&Path>,
    enabled: bool,
    task_inputs: (bool, bool),
    committed_lock: bool,
) {
    fs::write(dir.join(".nvmrc"), "24.0.0\n").unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/a":{"name":"a","version":"1.0.0"},"packages/b":{"name":"b","version":"1.0.0"},"node_modules/a":{"resolved":"packages/a","link":true},"node_modules/b":{"resolved":"packages/b","link":true}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        serde_json::json!({
            "futureFlags": {
                "experimentalSetup": enabled,
                "affectedUsingTaskInputs": task_inputs.0,
                "filterUsingTasks": task_inputs.1
            },
            // Neither configured exclusions nor narrow task inputs may override
            // the managed lock's default-global status.
            "globalDependencies": ["!turbo.lock"],
            "tasks": {"build": {"inputs": ["src/**"], "outputs": []}}
        })
        .to_string(),
    )
    .unwrap();
    for name in ["a", "b"] {
        let package = dir.join("packages").join(name);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(
            package.join("package.json"),
            serde_json::json!({"name": name, "version": "1.0.0", "scripts": {"build": "echo build"}})
                .to_string(),
        )
        .unwrap();
        fs::write(package.join("src/index.js"), "export {};\n").unwrap();
    }
    if committed_lock {
        write_lock(dir, enabled.then_some(store).flatten(), 'a');
    }
    git(dir, &["init", "-q", "--initial-branch=main"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turborepo Test"]);
    commit(dir, "Initial");
}

fn json(output: Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "status: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_selection(dir: &Path, store: &Path, managed: bool, base: &str, head: &str) {
    let expected: BTreeSet<_> = if managed {
        ["a#build".to_string(), "b#build".to_string()].into()
    } else {
        BTreeSet::new()
    };
    let filter = if head.is_empty() {
        format!("--filter=[{base}]")
    } else {
        format!("--filter=[{base}...{head}]")
    };
    let store_env = store.to_str().unwrap();
    let unqualified_managed = managed_host_platform().is_none()
        && serde_json::from_slice::<serde_json::Value>(&fs::read(dir.join("turbo.json")).unwrap())
            .unwrap()["futureFlags"]["experimentalSetup"]
            == true
        && dir.join("turbo.lock").exists();
    for args in [
        vec!["run", "build", "--affected", "--dry=json"],
        vec!["run", "build", &filter, "--dry=json"],
    ] {
        let output = run_turbo_with_env(
            dir,
            &args,
            &[
                ("TURBO_SCM_BASE", base),
                ("TURBO_SCM_HEAD", head),
                ("TURBO_TOOL_STORE", store_env),
            ],
        );
        if unqualified_managed {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?}: {stderr}");
            assert!(
                stderr.contains("managed setup validation failed"),
                "{stderr}"
            );
            continue;
        }
        let result = json(output);
        let selected: BTreeSet<_> = result["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["taskId"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(selected, expected, "{args:?}");
    }

    let refs = if head.is_empty() {
        format!("base: \"{base}\"")
    } else {
        format!("base: \"{base}\", head: \"{head}\"")
    };
    let query = format!(
        "{{ affectedPackages({refs}) {{ items {{ name reason {{ __typename }} }} }} \
         affectedTasks({refs}) {{ items {{ fullName reason {{ __typename }} }} }} }}"
    );
    let output = run_turbo_with_env(dir, &["query", &query], &[("TURBO_TOOL_STORE", store_env)]);
    if unqualified_managed {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "query: {stderr}");
        assert!(
            stderr.contains("managed setup validation failed"),
            "{stderr}"
        );
        return;
    }
    let result = json(output);
    let packages = result["data"]["affectedPackages"]["items"]
        .as_array()
        .unwrap();
    let non_root: BTreeSet<_> = packages
        .iter()
        .filter_map(|package| package["name"].as_str().filter(|name| *name != "//"))
        .collect();
    assert_eq!(
        non_root,
        if managed {
            ["a", "b"].into()
        } else {
            BTreeSet::new()
        }
    );
    if managed {
        assert!(
            packages
                .iter()
                .all(|package| { package["reason"]["__typename"] == "DefaultGlobalFileChanged" })
        );
    }
    let tasks: BTreeSet<_> = result["data"]["affectedTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["fullName"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(tasks, expected);
}

fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    let store = temp.path().join("store");
    fs::create_dir_all(&dir).unwrap();
    (temp, dir, store)
}

#[test]
fn committed_setup_lock_changes_select_all_packages_in_both_modes() {
    for task_inputs in TASK_INPUT_MODES {
        let (_temp, dir, store) = dirs();
        fixture(&dir, Some(&store), true, task_inputs, true);
        write_lock(&dir, Some(&store), 'b');
        commit(&dir, "Update setup lock");
        assert_selection(&dir, &store, true, "HEAD~1", "HEAD");
        // A managed repository with no changes still selects nothing.
        assert_selection(&dir, &store, false, "HEAD", "HEAD");
    }
}

#[test]
fn setup_lock_changes_preserve_unconfigured_repositories() {
    for (enabled, committed_lock) in [(false, true), (false, false), (true, false)] {
        for task_inputs in TASK_INPUT_MODES {
            let (_temp, dir, store) = dirs();
            fixture(&dir, Some(&store), enabled, task_inputs, committed_lock);
            write_lock(&dir, enabled.then_some(store.as_path()), 'b');
            assert_selection(&dir, &store, false, "HEAD", "");
            if !committed_lock {
                git(&dir, &["add", "turbo.lock"]);
                assert_selection(&dir, &store, false, "HEAD", "");
            }
        }
    }
}

#[test]
fn committing_setup_lock_opts_change_detection_into_managed_mode() {
    for task_inputs in TASK_INPUT_MODES {
        let (_temp, dir, store) = dirs();
        fixture(&dir, Some(&store), true, task_inputs, false);
        write_lock(&dir, Some(&store), 'a');
        commit(&dir, "Commit setup lock");
        assert_selection(&dir, &store, true, "HEAD~1", "HEAD");
    }
}

#[test]
fn working_tree_setup_lock_deletion_is_global_in_both_modes() {
    for task_inputs in TASK_INPUT_MODES {
        let (_temp, dir, store) = dirs();
        fixture(&dir, Some(&store), true, task_inputs, true);
        fs::remove_file(dir.join("turbo.lock")).unwrap();
        assert_selection(&dir, &store, true, "HEAD", "");
    }
}

#[test]
fn package_local_setup_lock_is_not_global() {
    for task_inputs in TASK_INPUT_MODES {
        let (_temp, dir, store) = dirs();
        fixture(&dir, Some(&store), true, task_inputs, true);
        fs::write(dir.join("packages/a/turbo.lock"), "local resolution\n").unwrap();
        // Narrow task inputs exclude this package-local file. Package-level
        // affectedness may select a, but must not select the unrelated b.
        let query = r#"{ affectedTasks(base: "HEAD") { items { fullName } } }"#;
        let output = run_turbo_with_env(
            &dir,
            &["query", query],
            &[("TURBO_TOOL_STORE", store.to_str().unwrap())],
        );
        if managed_host_platform().is_none() {
            assert!(!output.status.success());
            continue;
        }
        let result = json(output);
        assert!(
            result["data"]["affectedTasks"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|task| { task["fullName"].as_str().unwrap() != "b#build" })
        );
    }
}
