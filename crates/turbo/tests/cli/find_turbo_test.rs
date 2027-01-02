#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    fs,
    path::{Path, PathBuf},
};

use turborepo_build_info::TurboState;

use crate::common::{combined_output, turbo_command};

fn turbo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_turbo"))
}

fn echo_args_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_echo_args"))
}

fn run_turbo_vv(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = turbo_command(cwd);
    cmd.env("TURBO_DOWNLOAD_LOCAL_ENABLED", "0");
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.args(args);
    cmd.output().expect("failed to execute turbo")
}

fn stdout_last_line(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().last().unwrap_or("").trim().to_string()
}

fn scoped_package_dir(nm_root: &Path) -> PathBuf {
    nm_root
        .join(TurboState::scoped_platform_package_scope())
        .join(TurboState::scoped_platform_package_dir())
}

fn install_local_binary(nm_root: &Path, version: &str, binary_source: &Path, symlink: bool) {
    let pkg_dir = scoped_package_dir(nm_root);
    let bin_dir = pkg_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(
        pkg_dir.join("package.json"),
        format!(r#"{{ "version": "{version}" }}"#),
    )
    .unwrap();
    let target = bin_dir.join(TurboState::binary_name());
    if symlink {
        #[cfg(unix)]
        std::os::unix::fs::symlink(binary_source, &target).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(binary_source, &target).unwrap();
    } else {
        fs::copy(binary_source, &target).unwrap();
    }
}

#[test]
fn test_self_invocation_detected() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{ "name": "self", "packageManager": "npm@1.0.0" }"#,
    )
    .unwrap();
    install_local_binary(
        &tempdir.path().join("node_modules"),
        "2.0.0",
        &turbo_bin(),
        true,
    );

    let output = run_turbo_vv(tempdir.path(), &["--version", "-vv"], &[]);
    let combined = combined_output(&output);
    assert!(output.status.success(), "{combined}");
    assert!(
        combined.contains("Currently running turbo is local turbo"),
        "expected self-detection message, got: {combined}"
    );
}

#[test]
fn test_local_version_handoff_without_shim_flags() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{ "name": "hoisted" }"#,
    )
    .unwrap();
    install_local_binary(
        &tempdir.path().join("node_modules"),
        "1.0.0",
        &echo_args_bin(),
        false,
    );

    let output = run_turbo_vv(tempdir.path(), &["build", "--filter", "foo", "-vv"], &[]);
    let combined = combined_output(&output);
    assert!(output.status.success(), "{combined}");
    assert!(
        combined.contains("Local turbo version: 1.0.0"),
        "expected local turbo 1.0.0, got: {combined}"
    );
    let last_line = stdout_last_line(&output);
    assert_eq!(
        last_line.trim(),
        "build --filter foo -vv --",
        "old version should not get --skip-infer: {last_line}"
    );
}

#[test]
fn test_local_version_handoff_with_shim_flags() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{ "name": "hoisted" }"#,
    )
    .unwrap();
    install_local_binary(
        &tempdir.path().join("node_modules"),
        "1.8.0",
        &echo_args_bin(),
        false,
    );

    let output = run_turbo_vv(tempdir.path(), &["build", "--filter", "foo", "-vv"], &[]);
    let combined = combined_output(&output);
    assert!(output.status.success(), "{combined}");
    assert!(
        combined.contains("Local turbo version: 1.8.0"),
        "expected local turbo 1.8.0, got: {combined}"
    );
    let last_line = stdout_last_line(&output);
    assert_eq!(
        last_line.trim(),
        "--skip-infer build --filter foo -vv --single-package --",
        "new version should get --skip-infer: {last_line}"
    );
}

#[test]
fn test_yarn_rc_filename_env_handoff() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{ "name": "unplugged-env-moved" }"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join(".notyarnrc.yml"),
        "nodeLinker: pnp\npnpUnpluggedFolder: ./.moved/unplugged\n",
    )
    .unwrap();
    let unplugged_dir = format!(
        "{}-{}-npm-1.8.0-520925a700",
        TurboState::scoped_platform_package_scope(),
        TurboState::scoped_platform_package_dir()
    );
    let unplugged_nm = tempdir
        .path()
        .join(".moved")
        .join("unplugged")
        .join(unplugged_dir)
        .join("node_modules");
    install_local_binary(&unplugged_nm, "1.8.0", &echo_args_bin(), false);

    let output = run_turbo_vv(
        tempdir.path(),
        &["build", "--filter", "foo", "-vv"],
        &[("YARN_RC_FILENAME", ".notyarnrc.yml")],
    );
    let combined = combined_output(&output);
    assert!(output.status.success(), "{combined}");
    assert!(
        combined.contains("Local turbo version: 1.8.0"),
        "expected local turbo 1.8.0 via YARN_RC_FILENAME, got: {combined}"
    );
    let last_line = stdout_last_line(&output);
    assert_eq!(
        last_line.trim(),
        "--skip-infer build --filter foo -vv --single-package --"
    );
}
