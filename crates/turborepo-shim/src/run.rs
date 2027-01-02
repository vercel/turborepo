//! Shim decision logic.
//!
//! This module contains the decision function for the shim. The CLI executes
//! the returned [`Plan`].
#![allow(clippy::disallowed_methods)]

use std::{env, ffi::OsString, process, process::Stdio};

use dunce::canonicalize as fs_canonicalize;
use miette::Diagnostic;
use thiserror::Error;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_build_info::TurboState;
use turborepo_dirs::ConfigDirs;
use turborepo_ecosystems::inference::{RepoMode, RepoState};
use turborepo_repository::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_manager::JsPackageManager,
    repo_files::RepoFiles,
};
use turborepo_style::ColorConfig;
use which::which;

use crate::{
    Handoff,
    args::ShimArgs,
    capabilities::Requirement,
    local_turbo_config::LocalTurboConfig,
    local_turbo_state::{LocalTurboState, turbo_version_has_shim},
};

const TURBO_GLOBAL_WARNING_DISABLED: &str = "TURBO_GLOBAL_WARNING_DISABLED";

/// Environment variable name for the invocation directory.
/// This is set by the shim to communicate the original invocation directory
/// to the CLI when spawning local turbo or running the global turbo.
pub const INVOCATION_DIR_ENV_VAR: &str = "TURBO_INVOCATION_DIR";

/// The `--cwd` the shim consumed before starting a local CLI at the
/// repository root. Unset when no `--cwd` was given.
pub const INVOCATION_CWD_ENV_VAR: &str = "TURBO_INVOCATION_CWD";

/// Errors that can occur during shim execution (excluding CLI errors).
#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error(transparent)]
    #[diagnostic(transparent)]
    ManagedRun(#[from] crate::managed_run::Error),
    /// Error from argument parsing
    #[error(transparent)]
    #[diagnostic(transparent)]
    Args(#[from] crate::args::Error),

    /// Error from repository inference
    #[error(transparent)]
    Inference(#[from] turborepo_ecosystems::inference::Error),

    /// Failed to execute local turbo process
    #[error("Failed to execute local `turbo` process.")]
    LocalTurboProcess(#[source] std::io::Error),

    /// Failed to resolve local turbo path
    #[error("Failed to resolve local `turbo` path: {0}")]
    LocalTurboPath(String),

    /// Failed to find the package manager's runner
    #[error("Failed to find `{command}`: {source}")]
    PackageManagerNotFound {
        command: &'static str,
        #[source]
        source: which::Error,
    },

    /// Failed to execute turbo via the package manager
    #[error("Failed to execute `turbo` via the repository's package manager.")]
    DownloadedTurboProcess(#[source] std::io::Error),

    /// Failed to resolve repository root
    #[error("Failed to resolve repository root: {0}")]
    RepoRootPath(AbsoluteSystemPathBuf),

    /// Path error
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

/// Why the shim could not decide what to do with an invocation.
#[derive(Debug)]
pub enum PlanError<E> {
    /// Shim-level error (argument parsing, inference, local path, managed
    /// selection, etc.)
    Shim(Error),
    /// CLI-level error from the managed preflight
    Cli(E),
}

impl<E> From<Error> for PlanError<E> {
    fn from(error: Error) -> Self {
        Self::Shim(error)
    }
}

/// The outcome of planning an invocation, before anything runs or hands off.
pub type PlanResult<E> = Result<Plan, PlanError<E>>;

/// The process a [`Plan::HandOff`] starts in this invocation's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandOffKind {
    /// A repository-local `turbo` binary.
    LocalTurbo,
    /// A `turbo` downloaded through the repository's package manager.
    DownloadedTurbo,
}

impl HandOffKind {
    /// Converts a failed hand-off into the shim's diagnostic for this kind.
    pub fn process_error(self, source: std::io::Error) -> Error {
        match self {
            Self::LocalTurbo => Error::LocalTurboProcess(source),
            Self::DownloadedTurbo => Error::DownloadedTurboProcess(source),
        }
    }
}

/// The update check the CLI should run before carrying out a plan.
#[derive(Debug, Clone)]
pub struct UpdateCheck {
    /// Repository root whose configuration decides `noUpdateNotifier`.
    pub repo_root: AbsoluteSystemPathBuf,
    /// Custom root turbo.json path from the invocation, if any.
    pub root_turbo_json: Option<AbsoluteSystemPathBuf>,
    /// Version to compare with the latest release.
    pub current_version: String,
    /// Package manager used to infer the install command, if known.
    pub package_manager: Option<JsPackageManager>,
    /// Whether `--check-for-update` asked for an immediate check.
    pub force_update_check: bool,
}

/// What the shim decided to do for an invocation.
#[derive(Debug)]
pub enum Plan {
    /// Run this binary's CLI in-process.
    RunHere {
        /// Startup state passed to the in-process CLI.
        handoff: Handoff,
        /// Repository state inferred for this invocation, if any.
        repo_state: Option<Box<RepoState>>,
        /// UI configuration for the in-process CLI.
        ui: ColorConfig,
        /// Invocation directory to expose in `TURBO_INVOCATION_DIR` before
        /// running, when this branch sets it.
        invocation_dir: Option<AbsoluteSystemPathBuf>,
        /// Update check to run before executing the plan, when one is due.
        update_check: Option<UpdateCheck>,
    },
    /// Hand off to another `turbo` process.
    HandOff {
        /// The command to start in this invocation's place.
        command: process::Command,
        /// Which hand-off this is, for the spawn failure diagnostic.
        kind: HandOffKind,
        /// Update check to run before handing off, when one is due.
        update_check: Option<UpdateCheck>,
    },
}

impl Plan {
    /// The update check the CLI should run before carrying out this plan.
    pub fn update_check(&self) -> Option<&UpdateCheck> {
        match self {
            Self::RunHere { update_check, .. } | Self::HandOff { update_check, .. } => {
                update_check.as_ref()
            }
        }
    }

    fn with_update_check(mut self, update_check: Option<UpdateCheck>) -> Self {
        match &mut self {
            Self::RunHere {
                update_check: slot, ..
            }
            | Self::HandOff {
                update_check: slot, ..
            } => {
                *slot = update_check;
            }
        }
        self
    }
}

/// Decide what an invocation should do without running or handing off to it.
///
/// The returned [`Plan`] carries either the startup state for the in-process
/// CLI or the command for another `turbo` process. The caller carries it out.
#[tracing::instrument(skip_all)]
pub fn plan<E>(
    config_dirs: &ConfigDirs,
    args: ShimArgs,
    ui: ColorConfig,
    is_global_command: bool,
    managed_run_requirement: impl Fn(&AbsoluteSystemPath, ColorConfig) -> Result<Option<Requirement>, E>,
) -> PlanResult<E> {
    debug!("Global turbo version: {}", TurboState::version());

    if is_global_command || args.skip_infer {
        return Ok(plan_run_here(config_dirs, None, None, ui, None));
    }

    if is_turbo_binary_path_set() {
        let repo_state = {
            let _span = tracing::info_span!("repo_inference").entered();
            RepoState::infer_with_config(&args.cwd, args.root_turbo_json.as_deref())
                .map_err(Error::from)?
        };
        debug!("Repository Root: {}", repo_state.root);
        return Ok(plan_run_here(config_dirs, None, Some(repo_state), ui, None));
    }

    let repo_result = {
        let _span = tracing::info_span!("repo_inference").entered();
        RepoState::infer_with_config(&args.cwd, args.root_turbo_json.as_deref())
    };
    match repo_result {
        Ok(repo_state) => {
            debug!("Repository Root: {}", repo_state.root);
            plan_correct_turbo(config_dirs, repo_state, args, ui, &managed_run_requirement)
        }
        Err(err @ turborepo_ecosystems::inference::Error::NotFound(_)) => {
            debug!("Repository inference failed: {}", err);
            debug!("Running command as global turbo");
            Ok(plan_run_here(config_dirs, None, None, ui, None))
        }
        Err(err) => Err(Error::from(err).into()),
    }
}

/// Builds a `RunHere` plan with the resolved startup state.
fn plan_run_here(
    config_dirs: &ConfigDirs,
    global_warning: Option<String>,
    repo_state: Option<RepoState>,
    ui: ColorConfig,
    invocation_dir: Option<AbsoluteSystemPathBuf>,
) -> Plan {
    Plan::RunHere {
        handoff: Handoff::new(config_dirs.clone(), global_warning),
        repo_state: repo_state.map(Box::new),
        ui,
        invocation_dir,
        update_check: None,
    }
}

/// Plans the choice of local or global turbo for a repository.
///
/// Finds the nearest package.json, then finds the local turbo installation. If
/// the current binary is the local turbo installation, the plan runs this
/// binary; otherwise it hands off to the local turbo installation.
fn plan_correct_turbo<E>(
    config_dirs: &ConfigDirs,
    repo_state: RepoState,
    shim_args: ShimArgs,
    ui: ColorConfig,
    managed_run_requirement: &impl Fn(
        &AbsoluteSystemPath,
        ColorConfig,
    ) -> Result<Option<Requirement>, E>,
) -> PlanResult<E> {
    let requirement = match managed_run_requirement(&repo_state.root, ui) {
        Ok(requirement) => requirement,
        Err(error) => return Err(PlanError::Cli(error)),
    };
    if let Some(requirement) = requirement {
        let local = match LocalTurboState::infer_managed(&repo_state.root) {
            Ok(local) => local,
            Err(e) => return Err(Error::LocalTurboPath(e.to_string()).into()),
        };
        if let Some(local) = local {
            let capabilities = crate::capabilities::Capabilities::current(TurboState::version());
            if let Err(error) =
                crate::managed_run::select(&requirement, &capabilities, Some(local.binary()))
            {
                return Err(Error::from(error.declared(local.version())).into());
            }
            match managed_run_requirement(&repo_state.root, ui) {
                Ok(Some(current)) if current == requirement => {}
                Err(error) => return Err(PlanError::Cli(error)),
                _ => {
                    return Err(Error::LocalTurboPath(
                        "managed root changed during CLI selection; run turbo setup".into(),
                    )
                    .into());
                }
            }
            if local.local_is_self() {
                return Ok(plan_run_here(
                    config_dirs,
                    None,
                    Some(repo_state),
                    ui,
                    Some(shim_args.invocation_dir.clone()),
                ));
            }
            return plan_local_handoff(config_dirs, &repo_state, local, shim_args)
                .map_err(PlanError::from);
        }
        return Ok(plan_run_here(
            config_dirs,
            None,
            Some(repo_state),
            ui,
            Some(shim_args.invocation_dir.clone()),
        ));
    }
    let package_manager = repo_state
        .javascript
        .as_ref()
        .and_then(|javascript| javascript.package_manager.as_ref().ok());

    if let Some(turbo_state) = LocalTurboState::infer(&repo_state.root) {
        let update_check = plan_update_check(
            &shim_args,
            turbo_state.version(),
            package_manager,
            &repo_state.root,
        );
        let planned = if turbo_state.local_is_self() {
            debug!("Currently running turbo is local turbo.");
            plan_run_here(
                config_dirs,
                None,
                Some(repo_state),
                ui,
                Some(shim_args.invocation_dir.clone()),
            )
        } else {
            plan_local_handoff(config_dirs, &repo_state, turbo_state, shim_args)
                .map_err(PlanError::from)?
        };
        Ok(planned.with_update_check(update_check))
    } else if let Some(local_config) = LocalTurboConfig::infer(&repo_state) {
        debug!(
            "Found configuration for turbo version {}",
            local_config.turbo_version()
        );
        plan_downloaded_handoff(
            config_dirs,
            &repo_state,
            local_config.turbo_version(),
            shim_args,
        )
        .map_err(PlanError::from)
    } else {
        let version = TurboState::version();
        let update_check =
            plan_update_check(&shim_args, version, package_manager, &repo_state.root);

        debug!("Running command as global turbo");

        let should_warn_on_global = env::var(TURBO_GLOBAL_WARNING_DISABLED)
            .map_or(true, |disable| !matches!(disable.as_str(), "1" | "true"));

        let declared_version = repo_state.javascript.as_ref().and_then(|javascript| {
            javascript
                .package_json
                .dependencies
                .as_ref()
                .and_then(|deps| deps.get("turbo"))
                .or_else(|| {
                    javascript
                        .package_json
                        .dev_dependencies
                        .as_ref()
                        .and_then(|deps| deps.get("turbo"))
                })
        });

        let global_warning = if should_warn_on_global {
            let message = if let Some(declared_version) = declared_version {
                format!(
                    "No locally installed `turbo` found in your repository. Using globally \
                     installed version ({version}), which can cause unexpected \
                     behavior.\n\nInstalling the version in your repository ({declared_version}) \
                     before calling `turbo` will result in more predictable behavior across \
                     environments."
                )
            } else {
                format!(
                    "No locally installed `turbo` found in your repository. Using globally \
                     installed version ({version}). Using a specified version in your repository \
                     will result in more predictable behavior."
                )
            };
            debug!(%message, "global turbo warning");
            Some(message)
        } else {
            None
        };
        Ok(plan_run_here(
            config_dirs,
            global_warning,
            Some(repo_state),
            ui,
            Some(shim_args.invocation_dir.clone()),
        )
        .with_update_check(update_check))
    }
}

fn plan_update_check(
    shim_args: &ShimArgs,
    current_version: &str,
    package_manager: Option<&JsPackageManager>,
    repo_root: &AbsoluteSystemPath,
) -> Option<UpdateCheck> {
    shim_args.should_check_for_update().then(|| UpdateCheck {
        repo_root: repo_root.to_owned(),
        root_turbo_json: shim_args.root_turbo_json.clone(),
        current_version: current_version.to_owned(),
        package_manager: package_manager.cloned(),
        force_update_check: shim_args.force_update_check,
    })
}

fn plan_local_handoff(
    config_dirs: &ConfigDirs,
    repo_state: &RepoState,
    local_turbo_state: LocalTurboState,
    mut shim_args: ShimArgs,
) -> Result<Plan, Error> {
    let local_turbo_path = fs_canonicalize(local_turbo_state.binary()).map_err(|_| {
        Error::LocalTurboPath(local_turbo_state.binary().to_string_lossy().to_string())
    })?;
    debug!(
        "Running local turbo binary in {}\n",
        local_turbo_path.display()
    );
    let cwd = fs_canonicalize(&repo_state.root)
        .map_err(|_| Error::RepoRootPath(repo_state.root.clone()))?;

    let raw_args = modify_args_for_local(&mut shim_args, repo_state, local_turbo_state.version());

    let mut command = process::Command::new(local_turbo_path);
    command
        .args(&raw_args)
        .current_dir(cwd)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    apply_invocation_env(&mut command, &shim_args);
    apply_config_dirs(&mut command, config_dirs);

    Ok(Plan::HandOff {
        command,
        kind: HandOffKind::LocalTurbo,
        update_check: None,
    })
}

fn plan_downloaded_handoff(
    config_dirs: &ConfigDirs,
    repo_state: &RepoState,
    turbo_version: &str,
    mut shim_args: ShimArgs,
) -> Result<Plan, Error> {
    let package_manager = package_manager_for_download(repo_state);
    let (executable, runner_args) = turbo_download_command(&package_manager, turbo_version);
    debug!("Running turbo@{turbo_version} via {executable}");
    let command_path = which(executable).map_err(|source| Error::PackageManagerNotFound {
        command: executable,
        source,
    })?;
    let mut command = process::Command::new(command_path);
    command.args(runner_args);
    configure_downloaded_turbo(&mut command, repo_state, turbo_version, &mut shim_args)?;
    apply_config_dirs(&mut command, config_dirs);

    Ok(Plan::HandOff {
        command,
        kind: HandOffKind::DownloadedTurbo,
        update_check: None,
    })
}

/// Exports this invocation's directory and consumed `--cwd` to a handed-off
/// turbo.
///
/// TURBO_INVOCATION_DIR carries the directory the user invoked from, and
/// TURBO_INVOCATION_CWD carries only this invocation's resolved `--cwd`. An
/// outer invocation's value is cleared so it cannot leak into the child.
fn apply_invocation_env(command: &mut process::Command, shim_args: &ShimArgs) {
    command.env(INVOCATION_DIR_ENV_VAR, shim_args.invocation_dir.as_path());
    command.env_remove(INVOCATION_CWD_ENV_VAR);
    if shim_args.cwd != shim_args.invocation_dir {
        command.env(INVOCATION_CWD_ENV_VAR, shim_args.cwd.as_path());
    }
}

/// Exports the resolved config-directory overrides to a spawned turbo through
/// its environment, so the child sees the same absolute paths the shim used
/// without mutating this process's environment.
fn apply_config_dirs(command: &mut process::Command, config_dirs: &ConfigDirs) {
    config_dirs.apply_to_command(command);
}

fn package_manager_for_download(repo_state: &RepoState) -> JsPackageManager {
    let package_json = repo_state
        .javascript
        .as_ref()
        .map(|javascript| javascript.package_json.clone())
        .unwrap_or_default();
    JavaScriptWorkspace::resolve(
        &repo_state.root,
        &package_json,
        &RepoFiles::new(),
        PackageManagerFallback::DetectOrNpm,
    )
    .map(|resolved| resolved.into_package_manager())
    .unwrap_or(JsPackageManager::npm())
}

fn turbo_download_command(
    package_manager: &JsPackageManager,
    turbo_version: &str,
) -> (&'static str, Vec<String>) {
    let package = format!("turbo@{turbo_version}");
    let registry = package_manager.registry_command();
    (registry.executable, registry.args_for(&package))
}

fn configure_downloaded_turbo(
    command: &mut process::Command,
    repo_state: &RepoState,
    turbo_version: &str,
    shim_args: &mut ShimArgs,
) -> Result<(), Error> {
    let cwd = fs_canonicalize(&repo_state.root)
        .map_err(|_| Error::RepoRootPath(repo_state.root.clone()))?;
    let raw_args = modify_args_for_local(shim_args, repo_state, turbo_version);

    command
        .args(&raw_args)
        .current_dir(cwd)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    apply_invocation_env(command, shim_args);
    Ok(())
}

fn modify_args_for_local(
    shim_args: &mut ShimArgs,
    repo_state: &RepoState,
    local_version: &str,
) -> Vec<OsString> {
    let supports_skip_infer_and_single_package = turbo_version_has_shim(local_version);
    let already_has_single_package_flag = shim_args
        .remaining_turbo_args
        .contains(&"--single-package".to_string());
    let should_add_single_package_flag = repo_state.mode == RepoMode::SinglePackage
        && !already_has_single_package_flag
        && supports_skip_infer_and_single_package;

    debug!(
        "supports_skip_infer_and_single_package {:?}",
        supports_skip_infer_and_single_package
    );

    let mut raw_args: Vec<OsString> = if supports_skip_infer_and_single_package {
        vec!["--skip-infer".into()]
    } else {
        Vec::new()
    };

    raw_args.extend(shim_args.remaining_turbo_args.drain(..).map(OsString::from));

    if let Some(config) = &shim_args.root_turbo_json {
        raw_args.push(format!("--root-turbo-json={config}").into());
    }

    if should_add_single_package_flag {
        raw_args.push("--single-package".into());
    }

    raw_args.push("--".into());
    raw_args.append(&mut shim_args.forwarded_args);

    raw_args
}

/// Checks for `TURBO_BINARY_PATH` variable. If it is set,
/// we do not try to find local turbo, we simply run the command as
/// the current binary. This is due to legacy behavior of `TURBO_BINARY_PATH`
/// that lets users dynamically set the path of the turbo binary. Because
/// that conflicts with finding a local turbo installation and
/// executing that binary, these two features are fundamentally incompatible.
fn is_turbo_binary_path_set() -> bool {
    env::var("TURBO_BINARY_PATH").is_ok()
}

#[cfg(test)]
mod tests {
    use turborepo_ecosystems::inference::JavaScriptRoot;
    use turborepo_repository::package_manager::LockfileFormat;

    use super::*;

    fn no_managed_run(
        _: &AbsoluteSystemPath,
        _: ColorConfig,
    ) -> Result<Option<Requirement>, std::convert::Infallible> {
        Ok(None)
    }

    #[cfg(unix)]
    #[test]
    fn managed_dispatch_preserves_compatible_peers_and_never_downloads_or_substitutes_pins() {
        use std::os::unix::fs::PermissionsExt;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum ManagedDispatchFixture {
            AbsentPin,
            DamagedPin,
            IncompatiblePeer,
            CompatiblePeer,
            MutatedRootDuringSelection,
        }

        const CASES: [ManagedDispatchFixture; 5] = [
            ManagedDispatchFixture::AbsentPin,
            ManagedDispatchFixture::DamagedPin,
            ManagedDispatchFixture::IncompatiblePeer,
            ManagedDispatchFixture::CompatiblePeer,
            ManagedDispatchFixture::MutatedRootDuringSelection,
        ];

        let config_dirs = turborepo_dirs::ConfigDirs::default();
        let ui = ColorConfig::new(true);
        for case in CASES {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            root.join_component("package.json").create_with_contents(
                br#"{"name":"fixture","packageManager":"pnpm@10.0.0","devDependencies":{"turbo":"2.0.0"}}"#).unwrap();
            root.join_component("turbo.json")
                .create_with_contents(br#"{"futureFlags":{"experimentalSetup":true}}"#)
                .unwrap();
            let package = root.join_components(&[
                "node_modules",
                turborepo_build_info::TurboState::scoped_platform_package_scope(),
                turborepo_build_info::TurboState::scoped_platform_package_dir(),
            ]);
            let binary =
                package.join_components(&["bin", turborepo_build_info::TurboState::binary_name()]);
            let marker = root.join_component("peer-ran");
            if case != ManagedDispatchFixture::AbsentPin {
                std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
                package
                    .join_component("package.json")
                    .create_with_contents(br#"{"version":"2.0.0"}"#)
                    .unwrap();
                if case != ManagedDispatchFixture::DamagedPin {
                    let schemas = match case {
                        ManagedDispatchFixture::CompatiblePeer
                        | ManagedDispatchFixture::MutatedRootDuringSelection => "[0]",
                        _ => "[]",
                    };
                    let script = format!(
                        "#!/bin/sh\nif [ \"$1\" = '--__internal-managed-run-capabilities' ]; \
                         then\n  printf '%s\\n' \
                         '{{\"abiVersion\":1,\"cliVersion\":\"fixture\",\"managedRunSchemas\":\
                         {schemas}}}'\nelse\n  touch '{}'\n  exit 17\nfi\n",
                        marker
                    );
                    {
                        let stub = tempfile::Builder::new()
                            .prefix("fixture")
                            .tempfile_in(binary.parent().unwrap())
                            .unwrap()
                            .into_temp_path();
                        std::fs::write(&stub, &script).unwrap();
                        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                        stub.persist(&binary).unwrap();
                    }
                }
            }
            let requirement_calls = std::cell::Cell::new(0);
            let managed_run_requirement =
                |_: &AbsoluteSystemPath,
                 _: ColorConfig|
                 -> Result<Option<Requirement>, std::io::Error> {
                    requirement_calls.set(requirement_calls.get() + 1);
                    let current = if case == ManagedDispatchFixture::MutatedRootDuringSelection
                        && requirement_calls.get() > 1
                    {
                        None
                    } else {
                        Some(Requirement::new(0, ["node"]))
                    };
                    Ok(current)
                };
            let result = plan(
                &config_dirs,
                boundary_args(&root, None, None),
                ui,
                false,
                managed_run_requirement,
            );
            match case {
                ManagedDispatchFixture::AbsentPin => {
                    let Ok(Plan::RunHere {
                        repo_state: Some(state),
                        ..
                    }) = result
                    else {
                        panic!("no installed pin must run the current CLI in-process");
                    };
                    assert_eq!(state.root, root);
                }
                ManagedDispatchFixture::DamagedPin => assert!(matches!(
                    result,
                    Err(PlanError::Shim(Error::LocalTurboPath(_)))
                )),
                ManagedDispatchFixture::IncompatiblePeer => {
                    assert!(matches!(result, Err(PlanError::Shim(Error::ManagedRun(_)))))
                }
                ManagedDispatchFixture::CompatiblePeer => {
                    let Ok(Plan::HandOff {
                        mut command, kind, ..
                    }) = result
                    else {
                        panic!("compatible managed peer must be handed off");
                    };
                    assert_eq!(kind, HandOffKind::LocalTurbo);
                    assert_eq!(
                        std::path::Path::new(command.get_program())
                            .canonicalize()
                            .unwrap(),
                        binary.as_std_path().canonicalize().unwrap()
                    );
                    let status = command.status().unwrap();
                    assert_eq!(status.code(), Some(17));
                }
                ManagedDispatchFixture::MutatedRootDuringSelection => {
                    assert!(matches!(
                        result,
                        Err(PlanError::Shim(Error::LocalTurboPath(ref message)))
                            if message.contains("managed root changed")
                    ));
                    assert_eq!(requirement_calls.get(), 2);
                }
            }
            assert_eq!(
                marker.exists(),
                case == ManagedDispatchFixture::CompatiblePeer
            );
        }
    }

    #[test]
    fn local_handoff_carries_only_this_invocations_cwd() {
        type Envs = Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>;
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
            .unwrap();
        let package = root.join_components(&[
            "node_modules",
            turborepo_build_info::TurboState::scoped_platform_package_scope(),
            turborepo_build_info::TurboState::scoped_platform_package_dir(),
        ]);
        let binary =
            package.join_components(&["bin", turborepo_build_info::TurboState::binary_name()]);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        binary.create_with_contents(b"").unwrap();
        package
            .join_component("package.json")
            .create_with_contents(br#"{"version":"2.9.0"}"#)
            .unwrap();
        let config_dirs = turborepo_dirs::ConfigDirs::from_overrides(
            Some(root.join_component("turbo-config").to_string()),
            Some(root.join_component("vercel-config").to_string()),
        );
        for (cwd, expected) in [
            (root.clone(), None),
            (
                root.join_component("apps"),
                Some(root.join_component("apps")),
            ),
        ] {
            let args = boundary_args(&root, Some(&cwd), None);
            let planned = plan(
                &config_dirs,
                args,
                ColorConfig::new(true),
                false,
                no_managed_run,
            )
            .expect("an installed local CLI must be handed off");
            let Plan::HandOff { command, kind, .. } = planned else {
                panic!("an installed local CLI must receive the handoff");
            };
            assert_eq!(kind, HandOffKind::LocalTurbo);
            let envs: Envs = command
                .get_envs()
                .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
                .collect();
            let expected = expected.map(|path| path.as_std_path().as_os_str().to_owned());
            assert!(
                envs.contains(&(INVOCATION_CWD_ENV_VAR.into(), expected)),
                "{envs:?}"
            );
            let config_var = |name: &str| {
                envs.iter()
                    .find(|(key, _)| key.as_os_str() == std::ffi::OsStr::new(name))
                    .and_then(|(_, value)| value.clone())
            };
            assert_eq!(
                config_var("TURBO_CONFIG_DIR_PATH"),
                Some(std::ffi::OsString::from(config_dirs.turbo().unwrap()))
            );
            assert_eq!(
                config_var("VERCEL_CONFIG_DIR_PATH"),
                Some(std::ffi::OsString::from(config_dirs.vercel().unwrap()))
            );
            assert_eq!(config_var("__TURBO_GLOBAL_WARNING"), None, "{envs:?}");
        }
    }

    /// The startup arguments of `turbo run build --no-update-notifier`, in the
    /// directory `cwd` with `root_turbo_json` naming the config file.
    fn boundary_args(
        invocation_dir: &AbsoluteSystemPathBuf,
        cwd: Option<&AbsoluteSystemPathBuf>,
        root_turbo_json: Option<&AbsoluteSystemPathBuf>,
    ) -> ShimArgs {
        ShimArgs {
            cwd: cwd.cloned().unwrap_or_else(|| invocation_dir.clone()),
            invocation_dir: invocation_dir.clone(),
            skip_infer: false,
            verbosity: 0,
            force_update_check: false,
            remaining_turbo_args: ["run", "build", "--no-update-notifier"]
                .map(str::to_owned)
                .into(),
            forwarded_args: Vec::new(),
            color: false,
            no_color: false,
            root_turbo_json: root_turbo_json.cloned(),
            profile: None,
            anon_profile: None,
            heap: None,
        }
    }

    #[test]
    fn local_handoff_preserves_resolved_config_before_forwarded_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(b"{}")
            .unwrap();
        root.join_component("turbo.json")
            .create_with_contents(b"{}")
            .unwrap();
        let state = RepoState::infer_with_config(&root, None).unwrap();
        let config = root.join_component("turbo.jsonc");
        let mut args = boundary_args(&root, None, Some(&config));
        args.forwarded_args = vec![
            "--root-turbo-json=task-value".into(),
            "argument with spaces".into(),
        ];
        let raw = modify_args_for_local(&mut args, &state, "2.0.0");
        let separator = raw.iter().position(|arg| arg == "--").unwrap();
        assert!(
            raw[..separator].contains(
                &format!("--root-turbo-json={}", root.join_component("turbo.jsonc")).into()
            )
        );
        assert_eq!(
            &raw[separator + 1..],
            &["--root-turbo-json=task-value", "argument with spaces"]
        );
    }

    #[test_case::test_case("experimentalCargoWorkspaces", "Cargo.toml", "[workspace]\nmembers = []\n" ; "cargo")]
    #[test_case::test_case("experimentalPythonWorkspaces", "pyproject.toml", "[tool.uv.workspace]\nmembers = []\n" ; "python")]
    #[test_case::test_case("experimentalGoWorkspaces", "go.work", "go 1.24\n" ; "go")]
    fn native_root_reaches_cli_without_package_json(flag: &str, manifest: &str, contents: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(manifest)
            .create_with_contents(contents.as_bytes())
            .unwrap();
        root.join_component("turbo.json")
            .create_with_contents(format!(r#"{{"futureFlags":{{"{flag}":true}}}}"#).as_bytes())
            .unwrap();
        assert!(!root.join_component("package.json").exists());

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, None),
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .unwrap();
        let Plan::RunHere {
            repo_state: Some(state),
            ..
        } = planned
        else {
            panic!("a native workspace root must run the CLI in-process");
        };
        assert_eq!(state.root, root);
        assert_eq!(state.mode, RepoMode::MultiPackage);
        assert!(state.javascript.is_none());
    }

    #[test]
    fn a_config_path_beside_the_cwd_resolves_from_the_invocation_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let invocation_dir = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let root = invocation_dir.join_component("native");
        root.create_dir_all().unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents(b"[workspace]\nmembers = []\n")
            .unwrap();
        root.join_component("turbo.json")
            .create_with_contents(b"{}")
            .unwrap();
        let config = invocation_dir.join_component("custom.json");
        config
            .create_with_contents(br#"{"futureFlags":{"experimentalCargoWorkspaces":true}}"#)
            .unwrap();
        let args = boundary_args(&invocation_dir, Some(&root), Some(&config));
        assert_eq!(args.cwd, root);
        assert_eq!(args.root_turbo_json.as_ref(), Some(&config));

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            args,
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .unwrap();
        let Plan::RunHere {
            repo_state: Some(state),
            ..
        } = planned
        else {
            panic!("a config path beside the cwd must infer the repository root");
        };
        assert_eq!(state.root, root);
    }

    #[test]
    fn missing_repository_falls_back_to_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, None),
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .unwrap();
        assert!(matches!(
            planned,
            Plan::RunHere {
                repo_state: None,
                ..
            }
        ));
    }

    #[test_case::test_case("turbo.json", b"{", b"[workspace]\nmembers = []\n", None ; "malformed config")]
    #[test_case::test_case("custom.json", b"{", b"[workspace]\nmembers = []\n", Some("custom.json") ; "malformed custom config")]
    #[test_case::test_case("turbo.json", br#"{"futureFlags":{"experimentalCargoWorkspaces":true}}"#, b"[workspace", None ; "malformed native manifest")]
    fn malformed_inference_does_not_run_cli(
        config_name: &str,
        config: &[u8],
        manifest: &[u8],
        root_turbo_json: Option<&str>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(config_name)
            .create_with_contents(config)
            .unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents(manifest)
            .unwrap();
        let config = root_turbo_json.map(|name| root.join_component(name));
        match plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, config.as_ref()),
            ColorConfig::new(true),
            false,
            no_managed_run,
        ) {
            Err(PlanError::Shim(Error::Inference(err))) => {
                assert!(!matches!(
                    err,
                    turborepo_ecosystems::inference::Error::NotFound(_)
                ));
            }
            _ => panic!("malformed inference must preserve its error"),
        }
    }

    #[test]
    fn test_download_runners() {
        for (manager, executable, prefix) in [
            (JsPackageManager::npm(), "npx", vec!["--yes"]),
            (JsPackageManager::yarn(), "npx", vec!["--yes"]),
            (JsPackageManager::berry(), "yarn", vec!["dlx"]),
            (JsPackageManager::pnpm(), "pnpm", vec!["dlx"]),
            (JsPackageManager::pnpm6(), "pnpm", vec!["dlx"]),
            (JsPackageManager::pnpm9(), "pnpm", vec!["dlx"]),
            (JsPackageManager::bun(), "bun", vec!["x"]),
            (JsPackageManager::vlt(), "vlx", vec!["--yes", "--"]),
            (JsPackageManager::nub(LockfileFormat::Npm), "nubx", vec![]),
            (JsPackageManager::aube(LockfileFormat::Npm), "aubx", vec![]),
        ] {
            let (actual_executable, args) = turbo_download_command(&manager, "2.0.3");
            assert_eq!(actual_executable, executable);
            let expected: Vec<_> = prefix.into_iter().chain(["turbo@2.0.3"]).collect();
            assert_eq!(args, expected);
        }
    }

    #[test]
    fn test_bun_download_with_and_without_package_manager() -> Result<(), Box<dyn std::error::Error>>
    {
        for package_json in [
            br#"{"packageManager":"bun@1.3.0"}"#.as_slice(),
            br#"{"devEngines":{"packageManager":{"name":"bun","version":"1.4.2"}}}"#.as_slice(),
            br#"{}"#.as_slice(),
        ] {
            let tmpdir = tempfile::tempdir()?;
            let root = AbsoluteSystemPathBuf::try_from(tmpdir.path())?;
            root.join_component("package.json")
                .create_with_contents(package_json)?;
            root.join_component("bun.lock")
                .create_with_contents(b"{}")?;
            let repo = RepoState::infer(&root)?;
            assert_eq!(package_manager_for_download(&repo), JsPackageManager::bun());
            assert_eq!(
                turbo_download_command(&package_manager_for_download(&repo), "2.0.3"),
                ("bun", vec!["x".into(), "turbo@2.0.3".into()])
            );
        }
        Ok(())
    }

    #[test]
    fn test_download_configuration() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = tempfile::tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(tmpdir.path())?;
        let invocation_dir = root.join_component("app");
        let repo = RepoState {
            root: root.clone(),
            mode: RepoMode::SinglePackage,
            javascript: Some(JavaScriptRoot {
                package_json: Default::default(),
                package_manager: Ok(JsPackageManager::bun()),
            }),
        };
        for (version, expected) in [
            (
                "2.0.3",
                vec![
                    "x",
                    "turbo@2.0.3",
                    "--skip-infer",
                    "run",
                    "build",
                    "--single-package",
                    "--",
                    "--task-flag",
                ],
            ),
            (
                "1.6.0",
                vec!["x", "turbo@1.6.0", "run", "build", "--", "--task-flag"],
            ),
        ] {
            let mut args = ShimArgs {
                cwd: root.clone(),
                invocation_dir: invocation_dir.clone(),
                skip_infer: false,
                verbosity: 0,
                force_update_check: false,
                remaining_turbo_args: vec!["run".into(), "build".into()],
                forwarded_args: vec!["--task-flag".into()],
                color: false,
                no_color: false,
                root_turbo_json: None,
                profile: None,
                anon_profile: None,
                heap: None,
            };
            let (executable, runner_args) =
                turbo_download_command(&JsPackageManager::bun(), version);
            let mut command = process::Command::new(executable);
            command.args(runner_args);
            configure_downloaded_turbo(&mut command, &repo, version, &mut args)?;
            assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
            assert_eq!(
                command.get_current_dir(),
                Some(fs_canonicalize(&root)?.as_path())
            );
            assert!(command.get_envs().any(|(key, value)| {
                key == INVOCATION_DIR_ENV_VAR
                    && value == Some(invocation_dir.as_std_path().as_os_str())
            }));
            assert!(command.get_envs().any(|(key, value)| {
                key == INVOCATION_CWD_ENV_VAR && value == Some(root.as_std_path().as_os_str())
            }));
        }
        Ok(())
    }

    #[test]
    fn downloaded_handoff_carries_only_this_invocations_cwd()
    -> Result<(), Box<dyn std::error::Error>> {
        type Envs = Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>;
        let tmpdir = tempfile::tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(tmpdir.path())?;
        let repo = RepoState {
            root: root.clone(),
            mode: RepoMode::SinglePackage,
            javascript: Some(JavaScriptRoot {
                package_json: Default::default(),
                package_manager: Ok(JsPackageManager::bun()),
            }),
        };
        for (cwd, expected) in [
            (root.clone(), None),
            (
                root.join_component("apps"),
                Some(root.join_component("apps")),
            ),
        ] {
            let mut args = boundary_args(&root, Some(&cwd), None);
            let (executable, runner_args) =
                turbo_download_command(&JsPackageManager::bun(), "2.0.3");
            let mut command = process::Command::new(executable);
            command.args(runner_args);
            configure_downloaded_turbo(&mut command, &repo, "2.0.3", &mut args)?;
            let envs: Envs = command
                .get_envs()
                .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
                .collect();
            let expected = expected.map(|path| path.as_std_path().as_os_str().to_owned());
            assert!(
                envs.contains(&(INVOCATION_CWD_ENV_VAR.into(), expected)),
                "{envs:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn global_command_plan_runs_the_in_process_cli() {
        let cwd = AbsoluteSystemPathBuf::cwd().unwrap();
        let mut args = boundary_args(&cwd, None, None);
        args.remaining_turbo_args = vec!["--help".into()];
        assert!(RepoState::infer(&args.cwd).is_ok());
        let ui = ColorConfig::new(true);
        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            args,
            ui,
            true,
            no_managed_run,
        )
        .unwrap();
        let Plan::RunHere {
            handoff,
            repo_state,
            ui: planned_ui,
            invocation_dir,
            update_check,
        } = planned
        else {
            panic!("a global command must run the in-process CLI");
        };
        assert!(repo_state.is_none());
        assert!(invocation_dir.is_none());
        assert!(handoff.global_warning().is_none());
        assert_eq!(planned_ui.should_strip_ansi(), ui.should_strip_ansi());
        assert!(update_check.is_none());
    }

    #[test]
    fn test_is_turbo_binary_path_set() {
        unsafe {
            std::env::remove_var("TURBO_BINARY_PATH");
        }
        assert!(!is_turbo_binary_path_set());
    }

    #[test]
    fn handoff_carries_global_warning_to_the_in_process_cli() {
        let handoff = Handoff::new(
            turborepo_dirs::ConfigDirs::default(),
            Some("no locally installed `turbo`".to_owned()),
        );
        assert_eq!(
            handoff.global_warning(),
            Some("no locally installed `turbo`")
        );
    }

    #[test]
    fn global_fallback_warning_reaches_the_in_process_cli() {
        if is_turbo_binary_path_set()
            || std::env::var(TURBO_GLOBAL_WARNING_DISABLED)
                .is_ok_and(|value| matches!(value.as_str(), "1" | "true"))
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                br#"{"name":"fixture","packageManager":"npm@10.0.0","devDependencies":{"turbo":"2.9.0"}}"#,
            )
            .unwrap();
        root.join_component("turbo.json")
            .create_with_contents(b"{}")
            .unwrap();

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, None),
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .expect("a repository without local turbo must run the global CLI");
        let Plan::RunHere { handoff, .. } = &planned else {
            panic!("global fallback must run the in-process CLI");
        };
        let warning = handoff
            .global_warning()
            .expect("global-install warning must be planned");
        assert!(warning.contains("2.9.0"), "{warning}");
    }

    #[test]
    fn global_fallback_plans_update_check_before_running_or_handing_off() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                br#"{"name":"fixture","packageManager":"pnpm@10.0.0","devDependencies":{"turbo":"2.9.0"}}"#,
            )
            .unwrap();
        root.join_component("turbo.json")
            .create_with_contents(b"{}")
            .unwrap();
        let mut args = boundary_args(&root, None, None);
        args.remaining_turbo_args = vec!["run".into(), "build".into()];
        args.force_update_check = true;

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            args,
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .expect("a repository without local turbo must run the global CLI");
        let update = planned
            .update_check()
            .expect("an eligible invocation must plan its update check");
        assert_eq!(update.repo_root, root);
        assert_eq!(update.current_version, TurboState::version());
        assert_eq!(update.package_manager, Some(JsPackageManager::pnpm9()));
        assert!(update.force_update_check);
        assert!(update.root_turbo_json.is_none());
    }

    fn install_hoisted_binary(
        root: &AbsoluteSystemPath,
        scoped: bool,
        version: &str,
        with_binary: bool,
    ) -> AbsoluteSystemPathBuf {
        let package = if scoped {
            root.join_components(&[
                "node_modules",
                TurboState::scoped_platform_package_scope(),
                TurboState::scoped_platform_package_dir(),
            ])
        } else {
            root.join_components(&["node_modules", TurboState::platform_package_name()])
        };
        package.create_dir_all().unwrap();
        package
            .join_component("package.json")
            .create_with_contents(format!(r#"{{"version":"{version}"}}"#))
            .unwrap();
        let binary = package.join_components(&["bin", TurboState::binary_name()]);
        if with_binary {
            binary.ensure_dir().unwrap();
            binary.create_with_contents(b"").unwrap();
        }
        binary
    }

    #[test]
    fn skip_infer_bypasses_local_handoff_and_managed_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
            .unwrap();
        install_hoisted_binary(&root, true, "2.5.0", true);

        let managed_calls = std::cell::Cell::new(0usize);
        let mut args = boundary_args(&root, None, None);
        args.skip_infer = true;
        args.force_update_check = true;

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            args,
            ColorConfig::new(true),
            false,
            |_, _| -> Result<Option<Requirement>, &'static str> {
                managed_calls.set(managed_calls.get() + 1);
                Ok(Some(Requirement::new(0, ["node"])))
            },
        )
        .expect("skip-infer must run in-process");

        let Plan::RunHere {
            handoff,
            repo_state,
            invocation_dir,
            update_check,
            ..
        } = planned
        else {
            panic!("skip-infer must not hand off to local turbo");
        };
        assert!(repo_state.is_none());
        assert!(invocation_dir.is_none());
        assert!(handoff.global_warning().is_none());
        assert!(update_check.is_none());
        assert_eq!(managed_calls.get(), 0);
    }

    #[test]
    fn plan_resolves_repo_root_and_invocation_env_across_cwd_forms() {
        type Envs = Vec<(OsString, Option<OsString>)>;
        let tmp = tempfile::tempdir().unwrap();
        let outer = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let repo_root = outer.join_component("subdir");
        repo_root.create_dir_all().unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
            .unwrap();
        let local_bin = install_hoisted_binary(&repo_root, true, "1.8.0", true);
        let nm_dir = repo_root.join_component("node_modules");

        for (label, invocation_dir, cwd_override) in [
            ("repo root", &repo_root, None),
            ("from node_modules subdir", &nm_dir, None),
            ("via --cwd to repo root", &outer, Some(&repo_root)),
            ("via --cwd to node_modules", &outer, Some(&nm_dir)),
        ] {
            let args = boundary_args(invocation_dir, cwd_override, None);
            let planned = plan(
                &turborepo_dirs::ConfigDirs::default(),
                args,
                ColorConfig::new(true),
                false,
                no_managed_run,
            )
            .unwrap_or_else(|err| panic!("{label}: unexpected error: {err:?}"));
            let Plan::HandOff { command, kind, .. } = planned else {
                panic!("{label}: expected local handoff");
            };
            assert_eq!(kind, HandOffKind::LocalTurbo, "{label}");
            assert_eq!(
                std::path::Path::new(command.get_program())
                    .canonicalize()
                    .unwrap(),
                local_bin.as_std_path().canonicalize().unwrap(),
                "{label}"
            );
            assert_eq!(
                command.get_current_dir(),
                Some(fs_canonicalize(&repo_root).unwrap().as_path()),
                "{label}"
            );
            let envs: Envs = command
                .get_envs()
                .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
                .collect();
            assert!(
                envs.contains(&(
                    INVOCATION_DIR_ENV_VAR.into(),
                    Some(invocation_dir.as_std_path().as_os_str().to_owned()),
                )),
                "{label}: {envs:?}"
            );
            let expected_cwd = cwd_override.map(|p| p.as_std_path().as_os_str().to_owned());
            assert!(
                envs.contains(&(INVOCATION_CWD_ENV_VAR.into(), expected_cwd)),
                "{label}: {envs:?}"
            );
        }
    }

    #[test]
    fn modify_args_for_local_version_and_repo_mode_matrix() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let cases: &[(&str, RepoMode, bool, &[&str])] = &[
            (
                "1.0.0",
                RepoMode::SinglePackage,
                false,
                &["build", "--filter", "foo", "--", "--extra"],
            ),
            (
                "1.6.3",
                RepoMode::MultiPackage,
                false,
                &["build", "--filter", "foo", "--", "--extra"],
            ),
            (
                "1.6.2-canary.1",
                RepoMode::SinglePackage,
                false,
                &["build", "--filter", "foo", "--", "--extra"],
            ),
            (
                "1.7.0-canary.0",
                RepoMode::SinglePackage,
                false,
                &[
                    "--skip-infer",
                    "build",
                    "--filter",
                    "foo",
                    "--single-package",
                    "--",
                    "--extra",
                ],
            ),
            (
                "1.8.0",
                RepoMode::SinglePackage,
                false,
                &[
                    "--skip-infer",
                    "build",
                    "--filter",
                    "foo",
                    "--single-package",
                    "--",
                    "--extra",
                ],
            ),
            (
                "1.8.0",
                RepoMode::SinglePackage,
                true,
                &[
                    "--skip-infer",
                    "build",
                    "--filter",
                    "foo",
                    "--single-package",
                    "--",
                    "--extra",
                ],
            ),
            (
                "1.8.0",
                RepoMode::MultiPackage,
                false,
                &["--skip-infer", "build", "--filter", "foo", "--", "--extra"],
            ),
        ];

        for &(version, mode, has_single_package, expected) in cases {
            let repo = RepoState {
                root: root.clone(),
                mode,
                javascript: None,
            };
            let mut args = boundary_args(&root, None, None);
            args.remaining_turbo_args = vec!["build".into(), "--filter".into(), "foo".into()];
            if has_single_package {
                args.remaining_turbo_args.push("--single-package".into());
            }
            args.forwarded_args = vec!["--extra".into()];

            let actual = modify_args_for_local(&mut args, &repo, version);
            let expected: Vec<OsString> = expected.iter().map(OsString::from).collect();
            assert_eq!(
                actual, expected,
                "version={version} mode={mode:?} has_single_package={has_single_package}"
            );
        }
    }

    #[test]
    fn plan_detects_self_invocation_for_unmanaged_and_managed_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
            .unwrap();
        let binary = install_hoisted_binary(&root, true, "2.5.0", false);
        binary.ensure_dir().unwrap();
        let current_exe = std::env::current_exe().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&current_exe, binary.as_std_path()).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&current_exe, binary.as_std_path()).unwrap();

        let planned = plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, None),
            ColorConfig::new(true),
            false,
            no_managed_run,
        )
        .expect("unmanaged self-invocation must run in-process");
        let Plan::RunHere {
            handoff,
            repo_state: Some(state),
            invocation_dir: Some(inv_dir),
            ..
        } = planned
        else {
            panic!("unmanaged self-invocation must plan RunHere with repo state");
        };
        assert_eq!(state.root, root);
        assert_eq!(inv_dir, root);
        assert!(handoff.global_warning().is_none());

        if cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(windows, target_arch = "x86_64")
        )) {
            let compatible = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                |_, _| -> Result<Option<Requirement>, std::convert::Infallible> {
                    Ok(Some(Requirement::new(0, ["node"])))
                },
            )
            .expect("managed compatible self-invocation must run in-process");
            assert!(matches!(
                compatible,
                Plan::RunHere {
                    repo_state: Some(_),
                    ..
                }
            ));
        }

        let incompatible = plan(
            &turborepo_dirs::ConfigDirs::default(),
            boundary_args(&root, None, None),
            ColorConfig::new(true),
            false,
            |_, _| -> Result<Option<Requirement>, std::convert::Infallible> {
                Ok(Some(Requirement::new(99, ["node"])))
            },
        );
        assert!(matches!(
            incompatible,
            Err(PlanError::Shim(Error::ManagedRun(_)))
        ));
    }

    #[test]
    fn plan_handles_missing_damaged_and_unresolvable_local_binaries_as_data() {
        let managed_req =
            |_: &AbsoluteSystemPath, _: ColorConfig| -> Result<Option<Requirement>, &'static str> {
                Ok(Some(Requirement::new(0, ["node"])))
            };

        {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            root.join_component("package.json")
                .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
                .unwrap();
            install_hoisted_binary(&root, true, "2.5.0", false);
            let legacy_bin = install_hoisted_binary(&root, false, "2.4.0", true);

            let unmanaged = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                no_managed_run,
            )
            .expect("unmanaged must fall through damaged scoped slot to valid legacy slot");
            let Plan::HandOff { command, kind, .. } = unmanaged else {
                panic!("expected local handoff to legacy slot");
            };
            assert_eq!(kind, HandOffKind::LocalTurbo);
            assert_eq!(
                std::path::Path::new(command.get_program())
                    .canonicalize()
                    .unwrap(),
                legacy_bin.as_std_path().canonicalize().unwrap()
            );

            let managed = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                managed_req,
            );
            assert!(matches!(
                managed,
                Err(PlanError::Shim(Error::LocalTurboPath(ref msg)))
                    if msg.contains("installed native CLI is damaged")
            ));
        }

        {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            root.join_component("package.json")
                .create_with_contents(
                    br#"{"packageManager":"npm@10.0.0","devDependencies":{"turbo":"2.5.0"}}"#,
                )
                .unwrap();
            install_hoisted_binary(&root, true, "2.5.0", false);

            let unmanaged = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                no_managed_run,
            )
            .expect("unmanaged must fall back to global when no valid binary exists");
            assert!(matches!(
                unmanaged,
                Plan::RunHere {
                    repo_state: Some(_),
                    ..
                }
            ));

            let managed = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                managed_req,
            );
            assert!(matches!(
                managed,
                Err(PlanError::Shim(Error::LocalTurboPath(ref msg)))
                    if msg.contains("installed native CLI is damaged")
            ));
        }

        for marker in [
            &["node_modules", "turbo"][..],
            &["node_modules", ".bin", "turbo"],
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            root.join_component("package.json")
                .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
                .unwrap();
            let path = root.join_components(marker);
            if marker.len() == 2 {
                path.create_dir_all().unwrap();
            } else {
                path.ensure_dir().unwrap();
                path.create_with_contents(b"").unwrap();
            }

            let unmanaged = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                no_managed_run,
            )
            .expect("unmanaged must fall back to global for pin marker without native binary");
            assert!(matches!(
                unmanaged,
                Plan::RunHere {
                    repo_state: Some(_),
                    ..
                }
            ));

            let managed = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                managed_req,
            );
            assert!(matches!(
                managed,
                Err(PlanError::Shim(Error::LocalTurboPath(ref msg)))
                    if msg.contains("installed repository CLI cannot be resolved")
            ));
        }

        {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            root.join_component("package.json")
                .create_with_contents(br#"{"packageManager":"npm@10.0.0"}"#)
                .unwrap();
            install_hoisted_binary(&root, true, "2.5.0", true);

            let err = plan(
                &turborepo_dirs::ConfigDirs::default(),
                boundary_args(&root, None, None),
                ColorConfig::new(true),
                false,
                |_, _| -> Result<Option<Requirement>, &'static str> { Err("preflight refused") },
            );
            assert!(matches!(err, Err(PlanError::Cli("preflight refused"))));
        }
    }
}
