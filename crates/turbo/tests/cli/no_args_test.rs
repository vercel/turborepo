#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo, run_turbo_with_env, setup, turbo_output_filters};

#[test]
fn test_no_args_prints_help() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &[]);
    assert!(!output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first_line, "The build system that makes ship happen",
        "expected help text as first line of stderr, got: {first_line}"
    );
}

#[test]
fn test_run_no_tasks_shows_potential_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("run_no_tasks", stdout.to_string());
    });
}

#[test]
fn test_run_no_tasks_escapes_terminal_controls_in_script_names() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let package_json = tempdir.path().join("apps/my-app/package.json");
    let mut package: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&package_json).unwrap()).unwrap();
    package["scripts"]["\u{1b}[2Kspoofed"] = serde_json::json!("echo spoofed");
    fs::write(
        &package_json,
        serde_json::to_string_pretty(&package).unwrap(),
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["run"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains('\u{1b}'),
        "raw control character in: {stdout:?}"
    );
    assert!(stdout.contains(r"\u{1b}[2Kspoofed"), "{stdout:?}");
}

#[test]
fn test_run_no_tasks_with_filter() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "--filter", "my-app"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("run_no_tasks_filtered", stdout.to_string());
    });
}

#[test]
fn test_watch_no_tasks_shows_potential_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["watch"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("watch_no_tasks", stdout.to_string());
    });
}

#[test]
fn test_env_var_for_run_does_not_change_no_args() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo_with_env(tempdir.path(), &[], &[("TURBO_LOG_ORDER", "stream")]);
    assert!(!output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first_line, "The build system that makes ship happen",
        "expected help text even with TURBO_LOG_ORDER set, got: {first_line}"
    );
}

#[test]
fn test_composable_config_run_no_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "composable_config", "npm@10.5.0", false)
        .unwrap();

    let output = run_turbo(tempdir.path(), &["run"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("composable_config_run_no_tasks", stdout.to_string());
    });
}

#[test]
fn test_composable_config_watch_no_tasks() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "composable_config", "npm@10.5.0", false)
        .unwrap();

    let output = run_turbo(tempdir.path(), &["watch"]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("composable_config_watch_no_tasks", stdout.to_string());
    });
}

#[cfg(unix)]
mod picker_pty_tests {
    use std::{
        fs,
        io::{Read, Write},
        path::Path,
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use serde_json::json;

    use crate::common::{self, setup};

    struct PickerPty {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        writer: Box<dyn Write + Send>,
        output: Arc<Mutex<Vec<u8>>>,
        reader_thread: thread::JoinHandle<()>,
    }

    fn spawn_picker_in_pty(dir: &Path, args: &[&str]) -> PickerPty {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("failed to create pty pair");

        let mut reader = pair
            .master
            .try_clone_reader()
            .expect("failed to clone pty reader");
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_clone = Arc::clone(&output);
        let reader_thread = thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => output_clone.lock().unwrap().extend_from_slice(&buffer[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        let writer = pair
            .master
            .take_writer()
            .expect("failed to take pty writer");

        let mut command = CommandBuilder::new(assert_cmd::cargo::cargo_bin("turbo"));
        command.args(args);
        command.cwd(dir);
        for key in common::ambient_turbo_env_keys() {
            command.env_remove(&key);
        }
        command.env("TERM", "xterm-256color");
        command.env("TURBO_GLOBAL_WARNING_DISABLED", "1");
        command.env("TURBO_PRINT_VERSION_DISABLED", "1");
        command.env("DO_NOT_TRACK", "1");
        command.env_remove("CI");
        command.env_remove("GITHUB_ACTIONS");

        let child = pair
            .slave
            .spawn_command(command)
            .expect("failed to spawn turbo in pty");

        PickerPty {
            child,
            writer,
            output,
            reader_thread,
        }
    }

    fn wait_for_output(output: &Arc<Mutex<Vec<u8>>>, needle: &str, timeout: Duration) {
        let found = crate::common::wait_until(timeout, Duration::from_millis(25), || {
            let output = output.lock().unwrap();
            let text = String::from_utf8_lossy(&output);
            text.contains(needle).then_some(())
        });
        if found.is_none() {
            let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
            panic!("timed out waiting for {needle:?} in PTY output:\n{text}");
        }
    }

    fn wait_for_exit(
        child: &mut Box<dyn portable_pty::Child + Send + Sync>,
        output: &Arc<Mutex<Vec<u8>>>,
        timeout: Duration,
    ) -> portable_pty::ExitStatus {
        let status = crate::common::wait_until(timeout, Duration::from_millis(25), || {
            child.try_wait().expect("failed polling pty child")
        });
        status.unwrap_or_else(|| {
            panic!(
                "timed out waiting for picker to exit; PTY output:\n{}",
                String::from_utf8_lossy(&output.lock().unwrap())
            )
        })
    }

    #[test]
    fn test_picker_exits_cleanly_on_shutdown_signals() {
        let tempdir = tempfile::tempdir().unwrap();
        setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false)
            .unwrap();

        for signal in [Signal::SIGTERM, Signal::SIGHUP] {
            let PickerPty {
                mut child,
                writer,
                output,
                reader_thread,
            } = spawn_picker_in_pty(tempdir.path(), &["run"]);

            wait_for_output(&output, "Search tasks or packages", Duration::from_secs(15));
            let pid = child.process_id().expect("pty child should have a pid") as i32;
            kill(Pid::from_raw(pid), signal).expect("failed to send signal to picker");

            let status = wait_for_exit(&mut child, &output, Duration::from_secs(5));
            assert!(
                status.success(),
                "picker should exit 0 on {signal:?}, got {status:?}"
            );
            drop(writer);
            let _ = reader_thread.join();
        }
    }

    fn setup_workspace_with_root_lint(dir: &Path) {
        setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();

        let root_pkg_path = dir.join("package.json");
        let mut root_pkg: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&root_pkg_path).unwrap()).unwrap();
        root_pkg["scripts"] = json!({ "lint": "echo root-lint" });
        fs::write(
            &root_pkg_path,
            serde_json::to_string_pretty(&root_pkg).unwrap(),
        )
        .unwrap();

        let turbo_json_path = dir.join("turbo.json");
        fs::write(
            &turbo_json_path,
            serde_json::to_string_pretty(&json!({
                "$schema": "https://turborepo.dev/schema.json",
                "tasks": {
                    "build": { "outputs": [] },
                    "lint": {},
                    "//#lint": {}
                }
            }))
            .unwrap(),
        )
        .unwrap();

        for pkg_dir in ["apps/my-app", "packages/util"] {
            let pkg_path = dir.join(pkg_dir).join("package.json");
            let mut pkg: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&pkg_path).unwrap()).unwrap();
            pkg["scripts"]["lint"] = json!("echo pkg-lint");
            fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
        }
    }

    fn extract_dry_run_task_ids(pty_output: &str) -> Vec<String> {
        let json_start = pty_output
            .find("{\r\n  \"id\"")
            .or_else(|| pty_output.find("{\n  \"id\""))
            .unwrap_or_else(|| panic!("no dry-run JSON found in PTY output:\n{pty_output}"));
        let json_slice = pty_output[json_start..].replace("\r\n", "\n");
        let parsed: serde_json::Value = serde_json::Deserializer::from_str(&json_slice)
            .into_iter::<serde_json::Value>()
            .next()
            .expect("expected a JSON object in dry-run output")
            .unwrap_or_else(|err| panic!("failed parsing dry-run JSON ({err}):\n{json_slice}"));
        let mut ids: Vec<String> = parsed["tasks"]
            .as_array()
            .expect("tasks array in dry-run JSON")
            .iter()
            .map(|task| task["taskId"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn test_picker_does_not_collapse_into_hidden_root_task() {
        let tempdir = tempfile::tempdir().unwrap();
        setup_workspace_with_root_lint(tempdir.path());

        // Case 1: Focus the `lint` group and press Enter.
        {
            let PickerPty {
                mut child,
                mut writer,
                output,
                reader_thread,
            } = spawn_picker_in_pty(tempdir.path(), &["run", "--dry=json"]);
            wait_for_output(&output, "Search tasks or packages", Duration::from_secs(15));
            writer.write_all(b"lint").unwrap();
            writer.flush().unwrap();
            wait_for_output(&output, "my-app#lint util#lint", Duration::from_secs(5));
            writer.write_all(b"\r").unwrap();
            writer.flush().unwrap();

            let status = wait_for_exit(&mut child, &output, Duration::from_secs(15));
            drop(writer);
            let _ = reader_thread.join();
            let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
            assert!(status.success(), "dry-run failed ({status:?}):\n{text}");
            assert_eq!(
                extract_dry_run_task_ids(&text),
                vec!["my-app#lint", "util#lint"]
            );
        }

        // Case 2: Select both displayed packages explicitly via Space on the group and
        // press Enter.
        {
            let PickerPty {
                mut child,
                mut writer,
                output,
                reader_thread,
            } = spawn_picker_in_pty(tempdir.path(), &["run", "--dry=json"]);
            wait_for_output(&output, "Search tasks or packages", Duration::from_secs(15));
            writer.write_all(b"lint").unwrap();
            writer.flush().unwrap();
            wait_for_output(&output, "All packages (2)", Duration::from_secs(5));
            writer.write_all(b" ").unwrap();
            writer.flush().unwrap();
            wait_for_output(&output, "2 selected", Duration::from_secs(5));
            writer.write_all(b"\r").unwrap();
            writer.flush().unwrap();

            let status = wait_for_exit(&mut child, &output, Duration::from_secs(15));
            drop(writer);
            let _ = reader_thread.join();
            let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
            assert!(status.success(), "dry-run failed ({status:?}):\n{text}");
            assert_eq!(
                extract_dry_run_task_ids(&text),
                vec!["my-app#lint", "util#lint"]
            );
        }
    }

    #[test]
    fn test_picker_uses_resolved_package_mode_in_cargo_workspace() {
        let tempdir = tempfile::tempdir().unwrap();
        setup::setup_integration_test(tempdir.path(), "cargo_monorepo", "npm@10.5.0", false)
            .unwrap();

        let PickerPty {
            mut child,
            mut writer,
            output,
            reader_thread,
        } = spawn_picker_in_pty(tempdir.path(), &["run", "--single-package", "--dry=json"]);
        // Cargo workspaces veto `--single-package`, so the picker should show
        // the multi-package Packages tab and let the user select an individual
        // crate.
        wait_for_output(&output, "Packages", Duration::from_secs(15));
        writer.write_all(b"lib-a#build").unwrap();
        writer.flush().unwrap();
        wait_for_output(&output, "turbo run lib-a#build", Duration::from_secs(5));
        writer.write_all(b"\r").unwrap();
        writer.flush().unwrap();

        let status = wait_for_exit(&mut child, &output, Duration::from_secs(15));
        drop(writer);
        let _ = reader_thread.join();
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        assert!(status.success(), "dry-run failed ({status:?}):\n{text}");
        assert_eq!(extract_dry_run_task_ids(&text), vec!["lib-a#build"]);
    }

    #[test]
    fn test_picker_excludes_unconfigured_scripts() {
        let tempdir = tempfile::tempdir().unwrap();
        setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false)
            .unwrap();

        // In `basic_monorepo`, `another/package.json` defines `dev`, which is
        // not configured in `turbo.json`. The picker must exclude it so users
        // cannot pick a task that fails with MissingTaskDefinition.
        let PickerPty {
            mut child,
            mut writer,
            output,
            reader_thread,
        } = spawn_picker_in_pty(tempdir.path(), &["run", "--dry=json"]);
        wait_for_output(&output, "Search tasks or packages", Duration::from_secs(15));
        writer.write_all(b"dev").unwrap();
        writer.flush().unwrap();
        wait_for_output(&output, "No matches. Tab to clear.", Duration::from_secs(5));

        writer.write_all(b"\tmy-app#build").unwrap();
        writer.flush().unwrap();
        wait_for_output(&output, "turbo run my-app#build", Duration::from_secs(5));
        writer.write_all(b"\r").unwrap();
        writer.flush().unwrap();

        let status = wait_for_exit(&mut child, &output, Duration::from_secs(15));
        drop(writer);
        let _ = reader_thread.join();
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        assert!(status.success(), "dry-run failed ({status:?}):\n{text}");
        assert_eq!(extract_dry_run_task_ids(&text), vec!["my-app#build"]);
    }
}

#[test]
fn test_no_task_help_path_does_not_open_cache() {
    for args in [vec!["run"], vec!["watch"]] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();

        let output = run_turbo(dir, &args);
        assert!(!output.status.success());
        assert!(
            !dir.join(".turbo/cache").exists(),
            "{args:?} opened a cache it does not use"
        );
    }
}
