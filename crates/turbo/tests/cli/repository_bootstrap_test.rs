#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path, process::Output};

use serde_json::{Value, json};

#[derive(Clone, Copy)]
struct Workspace {
    fixture: &'static str,
    flag: &'static str,
    marker: &'static str,
    invalid_marker: &'static str,
    member: &'static str,
    packages: &'static [(&'static str, &'static str)],
}

const CARGO: Workspace = Workspace {
    fixture: "cargo_pure_workspace",
    flag: "experimentalCargoWorkspaces",
    marker: "Cargo.toml",
    invalid_marker: "[workspace\n",
    member: "crates/app",
    packages: &[
        ("acme", ""),
        ("app", "crates/app"),
        ("lib-a", "crates/lib-a"),
    ],
};
const UV: Workspace = Workspace {
    fixture: "uv_pure_workspace",
    flag: "experimentalPythonWorkspaces",
    marker: "pyproject.toml",
    invalid_marker: "[tool.uv.workspace\n",
    member: "packages/py-app",
    packages: &[
        ("acme", ""),
        ("py-app", "packages/py-app"),
        ("py-lib", "packages/py-lib"),
    ],
};
const GO: Workspace = Workspace {
    fixture: "go_pure_workspace",
    flag: "experimentalGoWorkspaces",
    marker: "go.work",
    invalid_marker: "go 1.22\nuse (\n",
    member: "apps/api",
    packages: &[
        ("api", "apps/api"),
        ("go-workspace", ""),
        ("lib", "packages/lib"),
    ],
};

fn fixture(workspace: Workspace) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    crate::common::setup::copy_fixture(workspace.fixture, dir.path()).unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    assert!(!dir.path().join("package.json").exists());
    write_config(&dir.path().join("turbo.json"), workspace, true);
    dir
}

fn write_config(path: &Path, workspace: Workspace, enabled: bool) {
    fs::write(
        path,
        serde_json::to_vec_pretty(&json!({
            "futureFlags": { (workspace.flag): enabled },
            "tasks": {}
        }))
        .unwrap(),
    )
    .unwrap();
}

fn unrelated_package_json(dir: &Path) {
    fs::write(
        dir.join("package.json"),
        r#"{"name":"unrelated-js-package","private":true}"#,
    )
    .unwrap();
}

fn ls(cwd: &Path, config: Option<&Path>) -> Output {
    let environment = tempfile::tempdir().unwrap();
    let empty_path = environment.path().join("empty-path");
    let home = environment.path().join("home");
    fs::create_dir(&empty_path).unwrap();
    fs::create_dir(&home).unwrap();
    let mut command = crate::common::turbo_command(cwd);
    command
        .env("PATH", &empty_path)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env(
            "TURBO_CONFIG_DIR_PATH",
            environment.path().join("turbo-config"),
        )
        .env("TURBO_DOWNLOAD_LOCAL_ENABLED", "0")
        .env("GOENV", "off")
        .env("GOTOOLCHAIN", "local")
        .env_remove("GOWORK")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_HOME")
        .args(["ls", "--output=json"]);
    if let Some(config) = config {
        command.arg("--root-turbo-json").arg(config);
    }
    command.output().expect("execute the actual turbo binary")
}

fn assert_inventory(output: &Output, workspace: Workspace) -> Value {
    let diagnostics = crate::common::combined_output(output);
    assert!(output.status.success(), "{}\n{diagnostics}", output.status);
    let result: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("ls must emit JSON: {error}\n{diagnostics}"));
    assert_eq!(result["packageManager"], "", "{result}");
    let packages = result["packages"]["items"].as_array().unwrap();
    let mut actual: Vec<_> = packages
        .iter()
        .map(|package| {
            (
                package["name"].as_str().unwrap().to_owned(),
                package["path"].as_str().unwrap().replace('\\', "/"),
            )
        })
        .collect();
    actual.sort();
    let mut expected: Vec<_> = workspace
        .packages
        .iter()
        .map(|(name, path)| (name.to_string(), path.to_string()))
        .collect();
    expected.sort();
    assert_eq!(actual, expected, "{diagnostics}");
    assert_eq!(result["packages"]["count"], expected.len(), "{result}");
    result
}

fn root_and_nested_member_inventory(workspace: Workspace) -> tempfile::TempDir {
    let dir = fixture(workspace);
    let root_inventory = assert_inventory(&ls(dir.path(), None), workspace);

    let member = dir.path().join(workspace.member);
    unrelated_package_json(&member);
    fs::write(
        member.join("turbo.json"),
        r#"{"extends":["//"],"tasks":{}}"#,
    )
    .unwrap();
    let nested_inventory = assert_inventory(&ls(&member, None), workspace);
    assert_eq!(
        nested_inventory, root_inventory,
        "entrypoint must not change the repository inventory"
    );
    dir
}

#[test]
fn cargo_root_and_nested_member_inventory() {
    let dir = root_and_nested_member_inventory(CARGO);
    unrelated_package_json(dir.path());
    assert_inventory(&ls(dir.path(), None), CARGO);
}

#[test]
fn uv_root_and_nested_member_inventory() {
    let _dir = root_and_nested_member_inventory(UV);
}

#[test]
fn go_root_and_nested_member_inventory() {
    let _dir = root_and_nested_member_inventory(GO);
}

#[test]
fn explicit_config_selection_and_flag_isolation() {
    let workspace = CARGO;
    let dir = fixture(workspace);
    let external = tempfile::tempdir().unwrap();
    let configs = dir.path().join("configs");
    fs::create_dir(&configs).unwrap();

    let enabled_in_repo = configs.join("selected.json");
    let enabled_external = external.path().join("selected.json");
    let disabled_in_repo = configs.join("disabled.json");
    write_config(&enabled_in_repo, workspace, true);
    write_config(&enabled_external, workspace, true);
    write_config(&disabled_in_repo, workspace, false);

    let member = dir.path().join(workspace.member);
    unrelated_package_json(&member);

    // Explicit config (displaced external absolute or invocation-relative from a
    // nested member) selects flags without reanchoring root or reading a malformed
    // default turbo.json.
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    assert_inventory(&ls(&member, Some(&enabled_external)), workspace);
    assert_inventory(
        &ls(&member, Some(Path::new("../../configs/selected.json"))),
        workspace,
    );

    // Explicit disabled config must not borrow flags from an enabled default
    // turbo.json (from either root or nested member).
    write_config(&dir.path().join("turbo.json"), workspace, true);
    for (cwd, selected) in [
        (dir.path(), Path::new("configs/disabled.json")),
        (&member, Path::new("../../configs/disabled.json")),
    ] {
        let output = ls(cwd, Some(selected));
        let diagnostics = crate::common::combined_output(&output);
        assert!(!output.status.success(), "{diagnostics}");
        assert!(
            diagnostics.contains("Failed to find repository root")
                || diagnostics.contains("Unable to read package.json")
                || (diagnostics.contains("Could not resolve workspace")
                    && diagnostics.contains("packageManager")),
            "disabled selected config must not borrow turbo.json flags or require a native \
             subprocess:\n{diagnostics}"
        );
    }
}

#[test]
fn invalid_enabled_marker_surfaces_native_diagnostic() {
    for workspace in [CARGO, GO] {
        let dir = fixture(workspace);
        let member = dir.path().join(workspace.member);
        unrelated_package_json(&member);
        fs::write(dir.path().join(workspace.marker), workspace.invalid_marker).unwrap();

        for root_package_json in [false, true] {
            if root_package_json {
                unrelated_package_json(dir.path());
            }
            for cwd in [dir.path(), member.as_path()] {
                let output = ls(cwd, None);
                let diagnostics = crate::common::combined_output(&output);
                assert!(!output.status.success(), "{diagnostics}");
                assert!(
                    diagnostics.contains(workspace.marker) && diagnostics.contains("workspace at"),
                    "must retain native bootstrap diagnostic, not silently drop native \
                     support:\n{diagnostics}"
                );
                assert!(
                    !diagnostics.contains("Failed to find repository root")
                        && !diagnostics.contains("Missing `packageManager`"),
                    "native error must not become a generic/JavaScript fallback:\n{diagnostics}"
                );
            }
        }
    }
}

#[test]
fn displaced_javascript_config_does_not_reanchor_root() {
    let dir = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::create_dir(dir.path().join("configs")).unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.0.0"}"#,
    )
    .unwrap();
    let in_repo = dir.path().join("configs/selected.json");
    let outside = external.path().join("selected.json");
    fs::write(&in_repo, r#"{"tasks":{}}"#).unwrap();
    fs::write(&outside, r#"{"tasks":{}}"#).unwrap();

    for selected in [
        in_repo.as_path(),
        outside.as_path(),
        Path::new("configs/selected.json"),
    ] {
        let output = ls(dir.path(), Some(selected));
        assert!(
            output.status.success(),
            "{}",
            crate::common::combined_output(&output)
        );
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["packageManager"], "npm");
    }
}

#[test]
fn malformed_default_ancestor_requires_javascript_ownership() {
    for owns in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        let mut package = json!({"name":"outer", "packageManager":"npm@10.0.0"});
        if owns {
            package["workspaces"] = json!(["child"]);
        }
        fs::write(
            dir.path().join("package.json"),
            serde_json::to_vec(&package).unwrap(),
        )
        .unwrap();
        fs::write(dir.path().join("turbo.json"), "{").unwrap();
        let child = dir.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::write(
            child.join("package.json"),
            r#"{"name":"child","packageManager":"npm@10.0.0"}"#,
        )
        .unwrap();
        fs::write(child.join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
        let output = ls(&child, None);
        let diagnostics = crate::common::combined_output(&output);
        if owns {
            assert!(!output.status.success(), "{diagnostics}");
            assert!(
                diagnostics.contains("Unable to read repository configuration"),
                "{diagnostics}"
            );
        } else {
            assert!(output.status.success(), "{diagnostics}");
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["packageManager"], "npm");
        }
    }
}
