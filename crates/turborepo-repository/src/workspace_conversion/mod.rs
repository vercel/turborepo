//! Workspace discovery and conversion shared by every host.
//!
//! The repository model owns what a workspace is and how one package manager's
//! repository layout converts to another's. Hosts run processes, render
//! progress, and install dependencies.

mod convert;
mod managers;

use std::path::{Path, PathBuf};

pub use convert::{InstallMeta, all_install_metas, convert_finish, convert_start, install_meta};
pub use managers::{
    LockfileStep, ManagerSpecInfo, OperationOutput, clean, convert_lock, create, manager_specs,
    remove,
};
use serde::Serialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_package_manager::Family;

use crate::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_json::PackageJson,
    repo_description::RepoDescription,
    repo_files::RepoFiles,
};

/// A typed failure from a workspace operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversionError {
    pub kind: ConversionErrorKind,
    pub message: String,
}

impl ConversionError {
    pub fn new(kind: ConversionErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConversionError {}

/// The stable failure kinds exposed by the JavaScript package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConversionErrorKind {
    PackageManagerUnexpected,
    PackageManagerAlreadyInUse,
    PackageManagerUnableToDetect,
    PackageManagerUnsupportedVersion,
    PackageManagerCouldNotBeFound,
    PnpmWorkspaceParseError,
    BunWorkspaceGlobError,
    VltWorkspaceParseError,
    PackageJsonParseError,
    PackageJsonMissing,
    InvalidDirectory,
    ErrorRemovingNodeModules,
    Unknown,
}

impl ConversionErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PackageManagerUnexpected => "package_manager-unexpected",
            Self::PackageManagerAlreadyInUse => "package_manager-already_in_use",
            Self::PackageManagerUnableToDetect => "package_manager-unable_to_detect",
            Self::PackageManagerUnsupportedVersion => "package_manager-unsupported_version",
            Self::PackageManagerCouldNotBeFound => "package_manager-could_not_be_found",
            Self::PnpmWorkspaceParseError => "pnpm-workspace_parse_error",
            Self::BunWorkspaceGlobError => "bun-workspace_glob_error",
            Self::VltWorkspaceParseError => "vlt-workspace_parse_error",
            Self::PackageJsonParseError => "package_json-parse_error",
            Self::PackageJsonMissing => "package_json-missing",
            Self::InvalidDirectory => "invalid_directory",
            Self::ErrorRemovingNodeModules => "error_removing_node_modules",
            Self::Unknown => "unknown",
        }
    }
}

/// How a conversion operation reports progress to its host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversionEvent {
    pub kind: ConversionEventKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConversionEventKind {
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

impl ConversionEvent {
    pub(crate) fn new(kind: ConversionEventKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// What a conversion operation may change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ConversionOptions {
    pub dry: bool,
    pub skip_install: bool,
    pub ignore_unchanged_package_manager: bool,
}

/// The package manager a repository converts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertTarget {
    pub family: Family,
    pub version: Option<String>,
}

/// A repository workspace as the conversion operations see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    pub name: String,
    pub description: Option<String>,
    pub package_manager: Family,
    pub paths: ProjectPaths,
    pub workspace_data: WorkspaceData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectPaths {
    pub root: String,
    pub package_json: String,
    pub lockfile: String,
    pub node_modules: String,
    pub workspace_config: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceData {
    pub globs: Vec<String>,
    pub workspaces: Vec<Workspace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Workspace {
    pub name: String,
    pub description: Option<String>,
    pub paths: WorkspacePaths,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspacePaths {
    pub root: String,
    pub package_json: String,
    pub node_modules: String,
}

/// A project identity supplied by a caller that already has a description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    pub name: String,
    pub description: Option<String>,
}

impl Project {
    /// Discover the project at `root` through the shared repository model.
    pub fn discover(root: &str) -> Result<Self, ConversionError> {
        let root_path = AbsoluteSystemPathBuf::from_cwd(root).map_err(|error| {
            ConversionError::new(
                ConversionErrorKind::InvalidDirectory,
                format!(
                    "Could not find directory at {root}. Ensure the directory exists. ({error})"
                ),
            )
        })?;
        let root_string = root_path.as_str().to_owned();
        let metadata = std::fs::metadata(root_path.as_std_path());
        match metadata {
            Ok(metadata) if metadata.is_dir() => {}
            _ => {
                return Err(ConversionError::new(
                    ConversionErrorKind::InvalidDirectory,
                    format!(
                        "Could not find directory at {root_string}. Ensure the directory exists."
                    ),
                ));
            }
        }

        let package_json_path = root_path.join_component("package.json");
        let contents = match std::fs::read_to_string(package_json_path.as_std_path()) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConversionError::new(
                    ConversionErrorKind::PackageJsonMissing,
                    format!("no \"package.json\" found at {root_string}"),
                ));
            }
            Err(error) => {
                return Err(ConversionError::new(
                    ConversionErrorKind::Unknown,
                    format!("unexpected error reading \"package.json\" at {root_string}: {error}"),
                ));
            }
        };
        let package_json = PackageJson::load_from_str(&contents, package_json_path.as_str())
            .map_err(|_| {
                ConversionError::new(
                    ConversionErrorKind::PackageJsonParseError,
                    format!("failed to parse \"package.json\" at {root_string}"),
                )
            })?;

        let repo_files = RepoFiles::new();
        let resolved = JavaScriptWorkspace::resolve(
            &root_path,
            &package_json,
            &repo_files,
            PackageManagerFallback::InvalidDeclaration,
        )
        .map_err(|error| {
            ConversionError::new(
                ConversionErrorKind::PackageManagerUnableToDetect,
                error.to_string(),
            )
        })?;
        let description =
            RepoDescription::from_resolved(&root_path, &resolved).map_err(|error| {
                ConversionError::new(
                    ConversionErrorKind::PackageManagerUnableToDetect,
                    error.to_string(),
                )
            })?;
        Self::from_description(&description, None)
    }

    /// Derive a project from an already resolved repository description.
    pub fn from_description(
        description: &RepoDescription,
        identity: Option<ProjectIdentity>,
    ) -> Result<Self, ConversionError> {
        Self::from_description_parts(
            &description.root,
            description.package_manager.name,
            &description.package_manager.lockfile,
            description.globs.clone(),
            description
                .packages
                .iter()
                .map(|package| (package.name.clone(), package.path.clone()))
                .collect(),
            identity,
        )
    }

    /// Derive a project from the facts a description carries, without
    /// resolving the repository again.
    pub fn from_description_parts(
        root: &str,
        family: Family,
        lockfile_name: &str,
        globs: Vec<String>,
        packages: Vec<(String, String)>,
        identity: Option<ProjectIdentity>,
    ) -> Result<Self, ConversionError> {
        let root_path = Path::new(root);
        let identity = match identity {
            Some(identity) => identity,
            None => read_project_identity(root)?,
        };

        let lockfile = resolve_lockfile_path(root, family, lockfile_name);
        let workspace_config = resolve_workspace_config_path(root, family, lockfile_name, &globs);

        let workspaces = packages
            .iter()
            .map(|(name, path)| workspace_from_package(root, name, path))
            .collect();

        Ok(Self {
            name: identity.name,
            description: identity.description,
            package_manager: family,
            paths: ProjectPaths {
                root: root.to_string(),
                package_json: join_path(root_path, "package.json"),
                lockfile,
                node_modules: join_path(root_path, "node_modules"),
                workspace_config,
            },
            workspace_data: WorkspaceData { globs, workspaces },
        })
    }

    pub fn has_workspaces(&self) -> bool {
        !self.workspace_data.globs.is_empty()
    }
}

fn workspace_from_package(root: &str, name: &str, package_path: &str) -> Workspace {
    let mut workspace_root = PathBuf::from(root);
    for component in package_path
        .split('/')
        .filter(|component| !component.is_empty())
    {
        workspace_root.push(component);
    }
    let workspace_root_string = path_to_string(&workspace_root);
    Workspace {
        name: name.to_string(),
        description: read_manifest_description(&workspace_root),
        paths: WorkspacePaths {
            root: workspace_root_string.clone(),
            package_json: join_path(&workspace_root, "package.json"),
            node_modules: join_path(&workspace_root, "node_modules"),
        },
    }
}

fn read_project_identity(root: &str) -> Result<ProjectIdentity, ConversionError> {
    let fallback = ProjectIdentity {
        name: Path::new(root)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        description: None,
    };
    let package_json_path = Path::new(root).join("package.json");
    let Ok(contents) = std::fs::read_to_string(&package_json_path) else {
        return Ok(fallback);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return Ok(fallback);
    };
    let Some(object) = value.as_object() else {
        return Ok(fallback);
    };
    let name = object
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or(fallback.name);
    let description = object
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(ProjectIdentity { name, description })
}

fn read_manifest_description(workspace_root: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(workspace_root.join("package.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&contents).ok()?;
    value
        .as_object()?
        .get("description")?
        .as_str()
        .map(str::to_owned)
}

fn resolve_lockfile_path(root: &str, family: Family, lockfile: &str) -> String {
    let root_path = Path::new(root);
    if family == Family::Bun {
        let text_lockfile = root_path.join("bun.lock");
        if text_lockfile.exists() {
            return path_to_string(&text_lockfile);
        }
        let binary_lockfile = root_path.join("bun.lockb");
        if binary_lockfile.exists() {
            return path_to_string(&binary_lockfile);
        }
    }
    if lockfile == "pnpm-lock.yaml" {
        match family {
            Family::Nub => {
                for candidate in ["nub.lock", "lock.yaml"] {
                    let path = root_path.join(candidate);
                    if path.exists() {
                        return path_to_string(&path);
                    }
                }
            }
            Family::Aube => {
                let path = root_path.join("aube-lock.yaml");
                if path.exists() {
                    return path_to_string(&path);
                }
            }
            _ => {}
        }
    }
    join_path(root_path, lockfile)
}

fn resolve_workspace_config_path(
    root: &str,
    family: Family,
    lockfile: &str,
    _globs: &[String],
) -> Option<String> {
    let root_path = Path::new(root);
    let pnpm_workspace = root_path.join("pnpm-workspace.yaml");
    let is_pnpm_format = lockfile == "pnpm-lock.yaml";
    match family {
        Family::Pnpm => pnpm_workspace
            .exists()
            .then(|| path_to_string(&pnpm_workspace)),
        Family::Vlt => match crate::package_manager::vlt::get_configured_workspaces(
            &AbsoluteSystemPathBuf::try_from(root_path.to_path_buf()).ok()?,
            &RepoFiles::new(),
        ) {
            Ok(Some(workspaces)) if workspaces.source != "package.json" => {
                Some(join_path(root_path, workspaces.source))
            }
            Ok(_) => None,
            Err(_) => {
                // Invalid vlt workspace configuration is reported by discovery.
                None
            }
        },
        Family::Nub => {
            (is_pnpm_format && pnpm_workspace.exists()).then(|| path_to_string(&pnpm_workspace))
        }
        Family::Aube => {
            let aube_workspace = root_path.join("aube-workspace.yaml");
            if aube_workspace.exists() {
                Some(path_to_string(&aube_workspace))
            } else if is_pnpm_format && pnpm_workspace.exists() {
                Some(path_to_string(&pnpm_workspace))
            } else {
                None
            }
        }
        Family::Npm | Family::Yarn | Family::Bun => None,
    }
}

pub(crate) fn join_path(root: &Path, relative: &str) -> String {
    path_to_string(&root.join(relative))
}

pub(crate) fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
