#![cfg_attr(test, allow(dead_code))]

use std::collections::HashMap;

use napi_derive::napi;
use turborepo_repository::{
    package_manager::Family,
    workspace_conversion::{
        self, ConversionError, ConversionEvent, ConversionEventKind, ConversionOptions,
        ConvertTarget, InstallMeta, LockfileStep, Project, ProjectIdentity, ProjectPaths,
        Workspace, WorkspaceData, WorkspacePaths,
    },
};

#[napi(string_enum)]
#[derive(Clone, Copy)]
pub enum NativeConversionEventKind {
    Header,
    MainStep,
    RootHeader,
    RootStep,
    WorkspaceHeader,
    WorkspaceStep,
    SubStep,
    SubStepFailure,
    BlankLine,
}

impl From<ConversionEventKind> for NativeConversionEventKind {
    fn from(kind: ConversionEventKind) -> Self {
        match kind {
            ConversionEventKind::Header => Self::Header,
            ConversionEventKind::MainStep => Self::MainStep,
            ConversionEventKind::RootHeader => Self::RootHeader,
            ConversionEventKind::RootStep => Self::RootStep,
            ConversionEventKind::WorkspaceHeader => Self::WorkspaceHeader,
            ConversionEventKind::WorkspaceStep => Self::WorkspaceStep,
            ConversionEventKind::SubStep => Self::SubStep,
            ConversionEventKind::SubStepFailure => Self::SubStepFailure,
            ConversionEventKind::BlankLine => Self::BlankLine,
        }
    }
}

#[napi(object)]
pub struct NativeConversionEvent {
    pub kind: NativeConversionEventKind,
    pub message: String,
}

impl From<ConversionEvent> for NativeConversionEvent {
    fn from(event: ConversionEvent) -> Self {
        Self {
            kind: event.kind.into(),
            message: event.message,
        }
    }
}

#[napi(string_enum)]
#[derive(Clone, Copy)]
pub enum NativeLockfileStepKind {
    RemoveFile,
    RunCommand,
    RunCommandToFile,
}

#[napi(object)]
pub struct NativeLockfileStep {
    pub kind: NativeLockfileStepKind,
    pub path: Option<String>,
    pub program: Option<String>,
    pub args: Vec<String>,
    pub output_path: Option<String>,
}

impl From<LockfileStep> for NativeLockfileStep {
    fn from(step: LockfileStep) -> Self {
        match step {
            LockfileStep::RemoveFile { path } => Self {
                kind: NativeLockfileStepKind::RemoveFile,
                path: Some(path),
                program: None,
                args: Vec::new(),
                output_path: None,
            },
            LockfileStep::RunCommand { program, args } => Self {
                kind: NativeLockfileStepKind::RunCommand,
                path: None,
                program: Some(program),
                args,
                output_path: None,
            },
            LockfileStep::RunCommandToFile {
                program,
                args,
                output_path,
            } => Self {
                kind: NativeLockfileStepKind::RunCommandToFile,
                path: None,
                program: Some(program),
                args,
                output_path: Some(output_path),
            },
        }
    }
}

#[napi(object)]
pub struct NativeConversionError {
    pub kind: String,
    pub message: String,
}

impl From<ConversionError> for NativeConversionError {
    fn from(error: ConversionError) -> Self {
        Self {
            kind: error.kind.as_str().to_string(),
            message: error.message,
        }
    }
}

#[napi(object)]
pub struct NativeProjectPaths {
    pub root: String,
    pub package_json: String,
    pub lockfile: String,
    pub node_modules: String,
    pub workspace_config: Option<String>,
}

#[napi(object)]
pub struct NativeWorkspacePaths {
    pub root: String,
    pub package_json: String,
    pub node_modules: String,
}

#[napi(object)]
pub struct NativeWorkspace {
    pub name: String,
    pub description: Option<String>,
    pub paths: NativeWorkspacePaths,
}

#[napi(object)]
pub struct NativeWorkspaceData {
    pub globs: Vec<String>,
    pub workspaces: Vec<NativeWorkspace>,
}

#[napi(object)]
pub struct NativeWorkspaceProject {
    pub name: String,
    pub description: Option<String>,
    pub package_manager: String,
    pub paths: NativeProjectPaths,
    pub workspace_data: NativeWorkspaceData,
}

impl From<Project> for NativeWorkspaceProject {
    fn from(project: Project) -> Self {
        Self {
            name: project.name,
            description: project.description,
            package_manager: project.package_manager.name().to_string(),
            paths: NativeProjectPaths {
                root: project.paths.root,
                package_json: project.paths.package_json,
                lockfile: project.paths.lockfile,
                node_modules: project.paths.node_modules,
                workspace_config: project.paths.workspace_config,
            },
            workspace_data: NativeWorkspaceData {
                globs: project.workspace_data.globs,
                workspaces: project
                    .workspace_data
                    .workspaces
                    .into_iter()
                    .map(|workspace| NativeWorkspace {
                        name: workspace.name,
                        description: workspace.description,
                        paths: NativeWorkspacePaths {
                            root: workspace.paths.root,
                            package_json: workspace.paths.package_json,
                            node_modules: workspace.paths.node_modules,
                        },
                    })
                    .collect(),
            },
        }
    }
}

impl NativeWorkspaceProject {
    fn into_project(self) -> Result<Project, ConversionError> {
        let family = Family::parse(&self.package_manager).ok_or_else(|| {
            ConversionError::new(
                workspace_conversion::ConversionErrorKind::Unknown,
                format!("Unknown package manager: {}", self.package_manager),
            )
        })?;
        Ok(Project {
            name: self.name,
            description: self.description,
            package_manager: family,
            paths: ProjectPaths {
                root: self.paths.root,
                package_json: self.paths.package_json,
                lockfile: self.paths.lockfile,
                node_modules: self.paths.node_modules,
                workspace_config: self.paths.workspace_config,
            },
            workspace_data: WorkspaceData {
                globs: self.workspace_data.globs,
                workspaces: self
                    .workspace_data
                    .workspaces
                    .into_iter()
                    .map(|workspace| Workspace {
                        name: workspace.name,
                        description: workspace.description,
                        paths: WorkspacePaths {
                            root: workspace.paths.root,
                            package_json: workspace.paths.package_json,
                            node_modules: workspace.paths.node_modules,
                        },
                    })
                    .collect(),
            },
        })
    }
}

#[napi(object)]
pub struct NativeConvertTarget {
    pub name: String,
    pub version: Option<String>,
}

impl NativeConvertTarget {
    fn into_target(self) -> Result<ConvertTarget, ConversionError> {
        let family = Family::parse(&self.name).ok_or_else(|| {
            ConversionError::new(
                workspace_conversion::ConversionErrorKind::Unknown,
                format!("Unknown package manager: {}", self.name),
            )
        })?;
        Ok(ConvertTarget {
            family,
            version: self.version,
        })
    }
}

#[napi(object)]
pub struct NativeConversionOptions {
    pub dry: Option<bool>,
    pub skip_install: Option<bool>,
    pub ignore_unchanged_package_manager: Option<bool>,
}

fn conversion_options(options: Option<NativeConversionOptions>) -> ConversionOptions {
    let Some(options) = options else {
        return ConversionOptions::default();
    };
    ConversionOptions {
        dry: options.dry.unwrap_or(false),
        skip_install: options.skip_install.unwrap_or(false),
        ignore_unchanged_package_manager: options.ignore_unchanged_package_manager.unwrap_or(false),
    }
}

#[napi(object)]
pub struct NativeProjectIdentity {
    pub name: String,
    pub description: Option<String>,
}

#[napi(object)]
pub struct NativeDescriptionPackage {
    pub name: String,
    pub path: String,
}

#[napi(object)]
pub struct NativeProjectOutcome {
    pub project: Option<NativeWorkspaceProject>,
    pub error: Option<NativeConversionError>,
}

impl NativeProjectOutcome {
    fn from_result(result: Result<Project, ConversionError>) -> Self {
        match result {
            Ok(project) => Self {
                project: Some(project.into()),
                error: None,
            },
            Err(error) => Self {
                project: None,
                error: Some(error.into()),
            },
        }
    }
}

#[napi(object)]
pub struct NativeOperationOutcome {
    pub events: Vec<NativeConversionEvent>,
    pub steps: Vec<NativeLockfileStep>,
    pub error: Option<NativeConversionError>,
}

impl NativeOperationOutcome {
    fn from_result(result: Result<workspace_conversion::OperationOutput, ConversionError>) -> Self {
        match result {
            Ok(output) => Self {
                events: output.events.into_iter().map(Into::into).collect(),
                steps: output.steps.into_iter().map(Into::into).collect(),
                error: None,
            },
            Err(error) => Self {
                events: Vec::new(),
                steps: Vec::new(),
                error: Some(error.into()),
            },
        }
    }
}

#[napi(object)]
pub struct NativeInstallMeta {
    pub name: String,
    pub template: String,
    pub command: String,
    pub install_args: Vec<String>,
    pub version: String,
    pub executable: String,
    pub semver: String,
    pub is_default: Option<bool>,
}

impl From<InstallMeta> for NativeInstallMeta {
    fn from(meta: InstallMeta) -> Self {
        Self {
            name: meta.name,
            template: meta.template,
            command: meta.command,
            install_args: meta.install_args,
            version: meta.version,
            executable: meta.executable,
            semver: meta.semver,
            is_default: meta.is_default.then_some(true),
        }
    }
}

#[napi(object)]
pub struct NativeManagerSpecInfo {
    pub lock: String,
    pub keep_from: Vec<String>,
    pub convert_from: Vec<String>,
    pub workspace_config: String,
}

#[napi]
pub fn describe_workspace_project(root: String) -> NativeProjectOutcome {
    NativeProjectOutcome::from_result(Project::discover(&root))
}

#[napi]
pub fn project_from_repo_description(
    root: String,
    package_manager_name: String,
    lockfile: String,
    globs: Vec<String>,
    packages: Vec<NativeDescriptionPackage>,
    identity: Option<NativeProjectIdentity>,
) -> NativeProjectOutcome {
    let family = match Family::parse(&package_manager_name) {
        Some(family) => family,
        None => {
            return NativeProjectOutcome::from_result(Err(ConversionError::new(
                workspace_conversion::ConversionErrorKind::Unknown,
                format!("Unknown package manager: {package_manager_name}"),
            )));
        }
    };
    let identity = identity.map(|identity| ProjectIdentity {
        name: identity.name,
        description: identity.description,
    });
    NativeProjectOutcome::from_result(Project::from_description_parts(
        &root,
        family,
        &lockfile,
        globs,
        packages
            .into_iter()
            .map(|package| (package.name, package.path))
            .collect(),
        identity,
    ))
}

#[napi]
pub fn managers_create(
    project: NativeWorkspaceProject,
    target: NativeConvertTarget,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project.into_project().and_then(|project| {
        let target = target.into_target()?;
        workspace_conversion::create(
            &project,
            target.family,
            target.version.as_deref(),
            conversion_options(options),
        )
    });
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn managers_remove(
    project: NativeWorkspaceProject,
    target: NativeConvertTarget,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project.into_project().and_then(|project| {
        let target = target.into_target()?;
        workspace_conversion::remove(&project, target.family, conversion_options(options))
    });
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn managers_clean(
    project: NativeWorkspaceProject,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project
        .into_project()
        .and_then(|project| workspace_conversion::clean(&project, conversion_options(options)));
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn managers_convert_lock(
    project: NativeWorkspaceProject,
    target: NativeConvertTarget,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project.into_project().and_then(|project| {
        let target = target.into_target()?;
        workspace_conversion::convert_lock(&project, target.family, conversion_options(options))
    });
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn convert_start(
    project: NativeWorkspaceProject,
    target: NativeConvertTarget,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project.into_project().and_then(|project| {
        let target = target.into_target()?;
        workspace_conversion::convert_start(&project, &target, conversion_options(options))
    });
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn convert_finish(
    project: NativeWorkspaceProject,
    target: NativeConvertTarget,
    options: Option<NativeConversionOptions>,
) -> NativeOperationOutcome {
    let result = project.into_project().and_then(|project| {
        let target = target.into_target()?;
        workspace_conversion::convert_finish(&project, &target, conversion_options(options))
    });
    NativeOperationOutcome::from_result(result)
}

#[napi]
pub fn package_manager_install_meta(target: NativeConvertTarget) -> Option<NativeInstallMeta> {
    let target = target.into_target().ok()?;
    workspace_conversion::install_meta(target.family, target.version.as_deref()).map(Into::into)
}

#[napi]
pub fn package_manager_install_details() -> HashMap<String, Vec<NativeInstallMeta>> {
    workspace_conversion::all_install_metas()
        .into_iter()
        .map(|(family, metas)| {
            (
                family,
                metas.into_iter().map(Into::into).collect::<Vec<_>>(),
            )
        })
        .collect()
}

#[napi]
pub fn manager_specs() -> HashMap<String, NativeManagerSpecInfo> {
    workspace_conversion::manager_specs()
        .into_iter()
        .map(|(family, spec)| {
            (
                family,
                NativeManagerSpecInfo {
                    lock: spec.lock,
                    keep_from: spec.keep_from,
                    convert_from: spec.convert_from,
                    workspace_config: spec.workspace_config,
                },
            )
        })
        .collect()
}
