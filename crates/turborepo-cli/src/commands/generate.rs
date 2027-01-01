use std::{
    io,
    process::{Command, ExitStatus, Stdio},
};

use semver::Version;
use serde::Serialize;
use thiserror::Error;
use tracing::debug;
use turbopath::AbsoluteSystemPath;
use turborepo_process::spawn_child;
use turborepo_repository::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_json::PackageJson,
    package_manager::{Family, JsPackageManager},
    repo_description::RepoDescription,
    repo_files::RepoFiles,
};
use turborepo_telemetry::events::{EventBuilder, command::CommandEventBuilder};
use which::which;

use crate::{
    cli::{CliCommand, Error as CliError, GenerateCommand, GeneratorCustomArgs},
    commands::RepoCtx,
    get_version,
};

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

struct GenerateRepository {
    package_manager: JsPackageManager,
    description: Option<RepoDescription>,
}

#[derive(Serialize)]
struct GeneratePayload<'a, T: Serialize> {
    #[serde(flatten)]
    args: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_description: Option<&'a RepoDescription>,
}

fn repository_for_generate(repo_root: &AbsoluteSystemPath) -> GenerateRepository {
    let package_json_path = repo_root.join_component("package.json");
    let (package_json, can_describe) = match PackageJson::load(&package_json_path) {
        Ok(package_json) => (package_json, true),
        Err(error) => {
            debug!("Unable to read root package.json for @turbo/gen: {error}");
            (PackageJson::default(), false)
        }
    };
    let repo_files = RepoFiles::new();
    match JavaScriptWorkspace::resolve(
        repo_root,
        &package_json,
        &repo_files,
        PackageManagerFallback::DetectOrNpm,
    ) {
        Ok(resolved) => {
            let package_manager = *resolved.package_manager();
            let description = if can_describe {
                match RepoDescription::from_resolved(repo_root, &resolved) {
                    Ok(description) => Some(description),
                    Err(error) => {
                        debug!("Unable to describe repository for @turbo/gen: {error}");
                        None
                    }
                }
            } else {
                None
            };
            GenerateRepository {
                package_manager,
                description,
            }
        }
        Err(error) => {
            debug!("Unable to resolve repository package manager for @turbo/gen: {error}");
            GenerateRepository {
                package_manager: JsPackageManager::npm(),
                description: None,
            }
        }
    }
}

fn serialize_payload<T: Serialize>(
    args: &T,
    description: Option<&RepoDescription>,
) -> Result<String, Error> {
    Ok(serde_json::to_string(&GeneratePayload {
        args,
        repo_description: description,
    })?)
}

fn turbo_gen_command(package_manager: &JsPackageManager, tag: &str) -> PackageManagerCommand {
    let package = format!("@turbo/gen@{tag}");
    let registry = package_manager.registry_command();
    PackageManagerCommand {
        executable: registry.executable,
        args: registry.args_for(&package),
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

/// Plain version and dist-tag selectors are safe to log. Anything else, such
/// as a tarball URL that may embed credentials, is redacted.
fn redact_generator_tag(tag: &str) -> &str {
    let is_plain_identifier = !tag.is_empty()
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'));
    if is_plain_identifier {
        tag
    } else {
        "<redacted>"
    }
}

fn call_turbo_gen(
    command: &str,
    tag: &str,
    raw_args: &str,
    package_manager: &JsPackageManager,
) -> Result<i32, Error> {
    let mut package_manager_command = turbo_gen_command(package_manager, tag);

    debug!(
        "Running @turbo/gen@{} with package manager `{}` command `{}`",
        redact_generator_tag(tag),
        package_manager.name(),
        command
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

/// Runs `turbo generate`, delegating to `@turbo/gen` through the repository's
/// package manager.
pub(crate) struct Generate {
    pub tag: Option<String>,
    pub args: GeneratorCustomArgs,
    pub command: Option<GenerateCommand>,
}

fn resolve_tag(tag: Option<String>) -> String {
    tag.unwrap_or_else(|| get_version().to_string())
}

impl CliCommand for Generate {
    type Context = RepoCtx;
    const NAME: &'static str = "generate";

    async fn run(self, ctx: RepoCtx, event: CommandEventBuilder) -> Result<i32, CliError> {
        let Generate { tag, args, command } = self;
        let tag = resolve_tag(tag);
        let child_event = event.child();
        let exit_code = run(&ctx.repo_root, &tag, &command, &args, child_event)?;
        Ok(exit_code)
    }
}

fn run(
    repo_root: &AbsoluteSystemPath,
    tag: &str,
    command: &Option<GenerateCommand>,
    args: &GeneratorCustomArgs,
    telemetry: CommandEventBuilder,
) -> Result<i32, Error> {
    telemetry.track_generator_tag(tag);
    let repository = repository_for_generate(repo_root);
    if let Some(GenerateCommand::Workspace(workspace_args)) = command {
        let raw_args = serialize_payload(workspace_args, repository.description.as_ref())?;
        telemetry.track_generator_option("workspace");
        call_turbo_gen("workspace", tag, &raw_args, &repository.package_manager)
    } else {
        let raw_args = serialize_payload(args, repository.description.as_ref())?;
        telemetry.track_generator_option("run");
        call_turbo_gen("run", tag, &raw_args, &repository.package_manager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_generator_tags_in_logs() {
        assert_eq!(redact_generator_tag("1.2.3"), "1.2.3");
        assert_eq!(redact_generator_tag("2.0.0-canary.1"), "2.0.0-canary.1");
        assert_eq!(redact_generator_tag("latest"), "latest");

        for tag in [
            "https://user:secret@example.com/@turbo/gen/-/gen-1.0.0.tgz",
            "https://example.com/@turbo/gen/-/gen-1.0.0.tgz?sig=secret",
            "npm:@scope/gen@1.0.0",
            "file:../gen.tgz",
            "",
        ] {
            assert_eq!(redact_generator_tag(tag), "<redacted>", "{tag}");
        }
    }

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
            repository_for_generate(&repo_root).package_manager,
            JsPackageManager::pnpm9()
        );
    }

    #[test]
    fn serializes_generate_arguments_with_repo_description() {
        let tempdir = tempfile::tempdir().unwrap();
        std::fs::write(
            tempdir.path().join("package.json"),
            r#"{"packageManager":"pnpm@9.12.3"}"#,
        )
        .unwrap();
        std::fs::write(
            tempdir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::create_dir_all(tempdir.path().join("packages/app")).unwrap();
        std::fs::write(
            tempdir.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        )
        .unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let repository = repository_for_generate(&repo_root);
        let description = repository.description.expect("repository description");
        let args = crate::cli::GenerateWorkspaceArgs {
            name: Some("new-package".to_string()),
            ..Default::default()
        };

        let raw = serialize_payload(&args, Some(&description)).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(payload["name"], "new-package");
        assert_eq!(payload["repo_description"]["root"], repo_root.to_string());
        assert_eq!(
            payload["repo_description"]["packageManager"]["name"],
            "pnpm"
        );
        assert_eq!(
            payload["repo_description"]["globs"],
            serde_json::json!(["packages/*"])
        );
        assert_eq!(
            payload["repo_description"]["packages"],
            serde_json::json!([{"name": "app", "path": "packages/app"}])
        );
    }

    #[test]
    fn omits_repo_description_when_none_is_available() {
        let args = GeneratorCustomArgs::default();
        let payload: serde_json::Value =
            serde_json::from_str(&serialize_payload(&args, None).unwrap()).unwrap();
        assert!(payload.get("repo_description").is_none());
    }

    #[test]
    fn skips_description_when_root_package_json_cannot_be_parsed() {
        let tempdir = tempfile::tempdir().unwrap();
        std::fs::write(tempdir.path().join("package.json"), "not json").unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

        let repository = repository_for_generate(&repo_root);

        assert_eq!(repository.package_manager, JsPackageManager::npm());
        assert!(repository.description.is_none());
    }

    #[test]
    fn resolves_default_tag_to_current_version_and_preserves_explicit_tag() {
        let default_tag = resolve_tag(None);
        assert_eq!(default_tag, get_version());
        assert_ne!(default_tag, "latest");
        assert_eq!(resolve_tag(Some("1.2.3".to_string())), "1.2.3");
    }

    #[test]
    #[cfg(unix)]
    fn test_exit_code_signal_and_exit_statuses() {
        use std::os::unix::process::ExitStatusExt;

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
