use std::{
    io,
    process::{Command, ExitStatus, Stdio},
};

use semver::Version;
use thiserror::Error;
use tracing::debug;
use turbopath::AbsoluteSystemPath;
use turborepo_process::spawn_child;
use turborepo_repository::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_json::PackageJson,
    package_manager::{Family, JsPackageManager, LockfileFormat},
    repo_files::RepoFiles,
};
use turborepo_telemetry::events::command::CommandEventBuilder;
use which::which;

use crate::cli::{GenerateCommand, GeneratorCustomArgs};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Unable to run generate - missing requirements ({command}): {source}")]
    PackageManagerNotFound {
        command: &'static str,
        #[source]
        source: which::Error,
    },
    #[error("Failed to run package manager command: {0}")]
    PackageManagerCommandFailed(#[source] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, PartialEq, Eq)]
struct PackageManagerCommand {
    executable: &'static str,
    args: Vec<String>,
}

fn package_manager_for_generate(repo_root: &AbsoluteSystemPath) -> JsPackageManager {
    let package_json_path = repo_root.join_component("package.json");
    let package_json = PackageJson::load(&package_json_path).unwrap_or_default();
    JavaScriptWorkspace::resolve(
        repo_root,
        &package_json,
        &RepoFiles::new(),
        PackageManagerFallback::DetectOrNpm,
    )
    .map(|resolved| resolved.into_package_manager())
    .unwrap_or(JsPackageManager::npm())
}

fn turbo_gen_command(package_manager: &JsPackageManager, tag: &str) -> PackageManagerCommand {
    let package = format!("@turbo/gen@{tag}");
    match (package_manager.family(), package_manager.lockfile_format()) {
        (Family::Npm, _) => PackageManagerCommand {
            executable: "npx",
            args: vec!["--yes".to_string(), package],
        },
        (Family::Pnpm, _) => PackageManagerCommand {
            executable: "pnpm",
            args: vec!["dlx".to_string(), package],
        },
        (Family::Yarn, LockfileFormat::Berry) => PackageManagerCommand {
            executable: "yarn",
            args: vec!["dlx".to_string(), package],
        },
        (Family::Yarn, _) => PackageManagerCommand {
            executable: "npx",
            args: vec!["--yes".to_string(), package],
        },
        (Family::Bun, _) => PackageManagerCommand {
            executable: "bun",
            args: vec!["x".to_string(), package],
        },
        // vlx reads flags as its own until a `--`
        (Family::Vlt, _) => PackageManagerCommand {
            executable: "vlx",
            args: vec!["--yes".to_string(), "--".to_string(), package],
        },
        (Family::Nub, _) => PackageManagerCommand {
            executable: "nubx",
            args: vec![package],
        },
        (Family::Aube, _) => PackageManagerCommand {
            executable: "aubx",
            args: vec![package],
        },
    }
}

fn allow_pnpm_esbuild(package_manager_command: &mut PackageManagerCommand, version: &str) {
    // The `--allow-build` flag was introduced in pnpm v10.2.0. Passing it to
    // earlier versions (including 10.0.x and 10.1.x) causes pnpm to error out
    // with "Unknown option: 'allow-build'".
    let supports_allow_build = Version::parse(version.trim())
        .is_ok_and(|version| version.major > 10 || (version.major == 10 && version.minor >= 2));

    if supports_allow_build {
        package_manager_command
            .args
            .insert(0, "--allow-build=esbuild".to_string());
    }
}

fn call_turbo_gen(
    repo_root: &AbsoluteSystemPath,
    command: &str,
    tag: &String,
    raw_args: &str,
) -> Result<i32, Error> {
    let package_manager = package_manager_for_generate(repo_root);
    let mut package_manager_command = turbo_gen_command(&package_manager, tag);

    debug!(
        "Running @turbo/gen@{} with package manager `{}` command `{}` and args {:?}",
        tag,
        package_manager.name(),
        command,
        raw_args
    );
    let command_path = which(package_manager_command.executable).map_err(|source| {
        Error::PackageManagerNotFound {
            command: package_manager_command.executable,
            source,
        }
    })?;
    if package_manager.family() == Family::Pnpm
        && let Ok(output) = Command::new(&command_path).arg("--version").output()
        && output.status.success()
    {
        allow_pnpm_esbuild(
            &mut package_manager_command,
            String::from_utf8_lossy(&output.stdout).as_ref(),
        );
    }
    let mut package_manager_process = Command::new(command_path);
    package_manager_process
        .args(package_manager_command.args)
        .arg("raw")
        .arg(command)
        .args(["--json", raw_args])
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(config_dirs) = turborepo_dirs::ConfigDirs::installed() {
        config_dirs.apply_to_command(&mut package_manager_process);
    }

    let child = spawn_child(package_manager_process).map_err(Error::PackageManagerCommandFailed)?;
    let status = child.wait().map_err(Error::PackageManagerCommandFailed)?;
    Ok(exit_code(status))
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(2)
}

pub fn run(
    repo_root: &AbsoluteSystemPath,
    tag: &String,
    command: &Option<GenerateCommand>,
    args: &GeneratorCustomArgs,
    telemetry: CommandEventBuilder,
) -> Result<i32, Error> {
    telemetry.track_generator_tag(tag);
    // check if a subcommand was passed
    if let Some(GenerateCommand::Workspace(workspace_args)) = command {
        let raw_args = serde_json::to_string(&workspace_args)?;
        telemetry.track_generator_option("workspace");
        call_turbo_gen(repo_root, "workspace", tag, &raw_args)
    } else {
        // if no subcommand was passed, run the generate command as default
        let raw_args = serde_json::to_string(&args)?;
        telemetry.track_generator_option("run");
        call_turbo_gen(repo_root, "run", tag, &raw_args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_pnpm_dlx_for_pnpm() {
        assert_eq!(
            turbo_gen_command(&JsPackageManager::pnpm9(), "1.2.3"),
            PackageManagerCommand {
                executable: "pnpm",
                args: vec!["dlx".to_string(), "@turbo/gen@1.2.3".to_string()],
            }
        );
    }

    #[test]
    fn uses_vlx_for_vlt() {
        // the `--` keeps vlx from reading the generator's flags as its own
        assert_eq!(
            turbo_gen_command(&JsPackageManager::vlt(), "1.2.3"),
            PackageManagerCommand {
                executable: "vlx",
                args: vec![
                    "--yes".to_string(),
                    "--".to_string(),
                    "@turbo/gen@1.2.3".to_string()
                ],
            }
        );
    }

    #[test]
    fn allows_esbuild_for_modern_pnpm_dlx() {
        let mut command = turbo_gen_command(&JsPackageManager::pnpm9(), "1.2.3");

        allow_pnpm_esbuild(&mut command, "12.0.0\n");

        assert_eq!(
            command.args,
            vec![
                "--allow-build=esbuild".to_string(),
                "dlx".to_string(),
                "@turbo/gen@1.2.3".to_string(),
            ]
        );
    }

    #[test]
    fn does_not_pass_allow_build_to_legacy_pnpm() {
        let mut command = turbo_gen_command(&JsPackageManager::pnpm9(), "1.2.3");

        allow_pnpm_esbuild(&mut command, "9.15.9");

        assert_eq!(
            command.args,
            vec!["dlx".to_string(), "@turbo/gen@1.2.3".to_string()]
        );
    }

    #[test]
    fn does_not_pass_allow_build_to_pnpm_before_10_2() {
        for version in ["10.0.0", "10.1.5"] {
            let mut command = turbo_gen_command(&JsPackageManager::pnpm9(), "1.2.3");

            allow_pnpm_esbuild(&mut command, version);

            assert_eq!(
                command.args,
                vec!["dlx".to_string(), "@turbo/gen@1.2.3".to_string()],
                "pnpm {version} should not receive --allow-build"
            );
        }
    }

    #[test]
    fn passes_allow_build_to_pnpm_10_2() {
        let mut command = turbo_gen_command(&JsPackageManager::pnpm9(), "1.2.3");

        allow_pnpm_esbuild(&mut command, "10.2.0");

        assert_eq!(
            command.args,
            vec![
                "--allow-build=esbuild".to_string(),
                "dlx".to_string(),
                "@turbo/gen@1.2.3".to_string(),
            ]
        );
    }

    #[test]
    fn uses_npx_for_npm() {
        assert_eq!(
            turbo_gen_command(&JsPackageManager::npm(), "1.2.3"),
            PackageManagerCommand {
                executable: "npx",
                args: vec!["--yes".to_string(), "@turbo/gen@1.2.3".to_string()],
            }
        );
    }

    #[test]
    fn detects_pnpm_from_dev_engines_package_manager() {
        let tempdir = tempfile::tempdir().unwrap();
        std::fs::write(
            tempdir.path().join("package.json"),
            r#"{"devEngines":{"packageManager":{"name":"pnpm","version":"11.7.0"}}}"#,
        )
        .unwrap();
        std::fs::write(tempdir.path().join("pnpm-lock.yaml"), "").unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

        assert_eq!(
            package_manager_for_generate(&repo_root),
            JsPackageManager::pnpm9()
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_exit_code_signal_and_exit_statuses() {
        use std::os::unix::process::ExitStatusExt;

        // Normal clean exit
        assert_eq!(exit_code(ExitStatus::from_raw(0)), 0);
        // Non-zero exit code (shifted by 8 on Unix)
        assert_eq!(exit_code(ExitStatus::from_raw(1 << 8)), 1);
        assert_eq!(exit_code(ExitStatus::from_raw(42 << 8)), 42);
        // SIGINT (Ctrl-C) -> 128 + 2 = 130
        assert_eq!(exit_code(ExitStatus::from_raw(libc::SIGINT)), 130);
        // SIGTERM -> 128 + 15 = 143
        assert_eq!(exit_code(ExitStatus::from_raw(libc::SIGTERM)), 143);
    }
}
