pub mod aube;
pub mod berry;
pub mod bun;
pub mod javascript;
pub mod npm;
pub mod npmrc;
pub mod nub;
pub mod pnpm;
pub mod vlt;
pub mod yarn;
pub mod yarnrc;

use std::{
    fmt::{self, Display},
    fs,
    ops::Range,
    sync::LazyLock,
};

use bun::BunDetector;
use itertools::{Either, Itertools};
use miette::{Diagnostic, NamedSource, SourceSpan};
use node_semver::{SemverError, Version};
use npm::NpmDetector;
use regex::Regex;
use serde::Deserialize;
use thiserror::Error;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_METADATA_FILE_BYTES, RelativeUnixPath,
};
use turborepo_errors::Spanned;
use turborepo_lockfiles::Lockfile;
use turborepo_package_manager::{EntryError, Family, Spec, parse_entry, parse_spec};

use crate::{
    discovery,
    package_json::{self, PackageJson},
    package_manager::{pnpm::PnpmDetector, vlt::VltDetector, yarn::YarnDetector},
    repo_files::RepoFiles,
    workspaces::WorkspaceGlobs,
};

#[derive(Debug, Deserialize)]
struct PackageJsonWorkspaces {
    workspaces: Workspaces,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Clone)]
#[serde(untagged)]
enum Workspaces {
    TopLevel(Vec<String>),
    Nested { packages: Vec<String> },
}

impl AsRef<[String]> for Workspaces {
    fn as_ref(&self) -> &[String] {
        match self {
            Workspaces::TopLevel(packages) => packages.as_slice(),
            Workspaces::Nested { packages } => packages.as_slice(),
        }
    }
}

impl From<Workspaces> for Vec<String> {
    fn from(value: Workspaces) -> Self {
        match value {
            Workspaces::TopLevel(packages) => packages,
            Workspaces::Nested { packages } => packages,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum PackageManager {
    Berry,
    Npm,
    Pnpm9,
    Pnpm,
    Pnpm6,
    Yarn,
    Bun,
    /// vlt (<https://vlt.sh>)
    Vlt,
    /// nub (<https://nub.dev>). nub has no lockfile format of its own; it is
    /// lockfile-compatible with whatever the project already uses. `lockfile`
    /// holds the concrete package manager whose lockfile is present in the
    /// repository, which lockfile operations delegate to. See [`nub`].
    Nub {
        lockfile: Box<PackageManager>,
    },
    /// aube (<https://aube.jdx.dev>) reads and writes existing lockfile formats
    /// in place. `lockfile` holds the concrete package manager whose lockfile
    /// is present in the repository, which lockfile operations delegate to.
    Aube {
        lockfile: Box<PackageManager>,
    },
}

#[derive(Debug)]
pub struct MissingWorkspaceError {
    package_manager: PackageManager,
}

impl std::error::Error for MissingWorkspaceError {}

#[derive(Debug)]
pub struct NoPackageManager;

impl std::error::Error for NoPackageManager {}

impl Display for NoPackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "We did not find a package manager specified in your root package.json. \
        Please set the \"devEngines.packageManager\" property in your root package.json \
        or the legacy \"packageManager\" property (https://nodejs.org/api/packages.html#packagemanager) \
        or run `npx @turbo/codemod add-package-manager` in the root of your monorepo.")
    }
}

impl Display for MissingWorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let err = match self.package_manager {
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => {
                "pnpm-workspace.yaml: no packages found. Turborepo requires pnpm workspaces and \
                 thus packages to be defined in the root pnpm-workspace.yaml"
            }
            PackageManager::Yarn | PackageManager::Berry => {
                "package.json: no workspaces found. Turborepo requires yarn workspaces to be \
                 defined in the root package.json"
            }
            PackageManager::Npm => {
                "package.json: no workspaces found. Turborepo requires npm workspaces to be \
                 defined in the root package.json"
            }
            PackageManager::Bun => {
                "package.json: no workspaces found. Turborepo requires bun workspaces to be \
                 defined in the root package.json"
            }
            PackageManager::Vlt => {
                "vlt.json, package.json or pnpm-workspace.yaml: no workspaces found. Turborepo \
                 requires vlt workspaces to be defined in the root vlt.json, package.json or \
                 pnpm-workspace.yaml"
            }
            PackageManager::Nub { .. } => {
                "package.json: no workspaces found. Turborepo requires workspaces to be defined in \
                 the root package.json"
            }
            PackageManager::Aube { .. } => {
                "aube-workspace.yaml or package.json: no packages found. Turborepo requires \
                 workspaces to be defined in the root aube-workspace.yaml or package.json"
            }
        };
        write!(f, "{err}")
    }
}

impl From<PackageManager> for MissingWorkspaceError {
    fn from(value: PackageManager) -> Self {
        Self {
            package_manager: value,
        }
    }
}

impl From<wax::BuildError> for Error {
    fn from(value: wax::BuildError) -> Self {
        Self::Wax(Box::new(value))
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Workspace(#[from] MissingWorkspaceError),
    #[error("YAML parsing error: {0}")]
    ParsingYaml(#[from] serde_yaml_ng::Error),
    #[error("JSON parsing error: {0}")]
    ParsingJson(#[from] serde_json::Error),
    #[error("Globbing error: {0}")]
    Wax(Box<wax::BuildError>),
    #[error(transparent)]
    PackageJson(#[from] package_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
    #[error(transparent)]
    NoPackageManager(#[from] NoPackageManager),
    #[error("Multiple package managers in your repository: {}. Please use one package manager.", managers.join(", "))]
    MultiplePackageManagers { managers: Vec<String> },
    #[error("Invalid semantic version: {explanation}")]
    #[diagnostic(code(invalid_semantic_version))]
    InvalidVersion {
        explanation: String,
        #[label("version found here")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<String>,
    },
    #[error("Invalid utf8: {0}")]
    Utf8Error(#[from] std::string::FromUtf8Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(
        "Could not parse the `packageManager` field in package.json, expected to match regular \
         expression `{pattern}`."
    )]
    #[diagnostic(code(invalid_package_manager_field))]
    InvalidPackageManager {
        pattern: String,
        #[label("Invalid `packageManager` field")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<String>,
    },
    #[error("Invalid `devEngines.packageManager` field in package.json: {message}")]
    #[diagnostic(code(invalid_dev_engines_package_manager_field))]
    InvalidDevEnginesPackageManager {
        message: String,
        #[label("Invalid `devEngines.packageManager` field")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<String>,
    },
    #[error(
        "Package manager mismatch: `devEngines.packageManager` declares `{declared}`, but the \
         lockfile indicates `{detected}`."
    )]
    #[diagnostic(code(package_manager_lockfile_mismatch))]
    PackageManagerLockfileMismatch {
        declared: String,
        detected: String,
        #[label("Declared package manager")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<String>,
    },
    #[error(transparent)]
    WorkspaceGlob(#[from] crate::workspaces::Error),
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::Error),
    #[error("Lockfile not found at {0}")]
    LockfileMissing(AbsoluteSystemPathBuf),
    #[error("Discovering workspace: {0}")]
    WorkspaceDiscovery(#[from] discovery::Error),
    #[error("Missing `devEngines.packageManager` or legacy `packageManager` field in package.json")]
    MissingPackageManager,
    #[error(transparent)]
    Yarnrc(#[from] yarnrc::Error),
    #[error("Only found bun.lockb, please run `bun install --save-text-lockfile`")]
    BunBinaryLockfile,
    #[error(
        "Could not determine Yarn lockfile format from {0}. Expected a Yarn v1 header or Berry \
         __metadata block."
    )]
    UnrecognizedYarnLockfile(AbsoluteSystemPathBuf),
}

impl From<std::convert::Infallible> for Error {
    fn from(_: std::convert::Infallible) -> Self {
        unreachable!()
    }
}

/// Resolved manager plus the declaration that passed validation.
///
/// `declared_version` borrows from the `PackageJson` it was resolved from.
/// It is absent for a URL declaration or a lockfile fallback, so display
/// cannot show a version the resolver rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageManagerInfo<'a> {
    manager: PackageManager,
    declared_version: Option<&'a str>,
}

impl Display for PackageManagerInfo<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.declared_version {
            Some(version) => write!(f, "{}@{version}", self.manager.command()),
            None => f.write_str(self.manager.command()),
        }
    }
}

impl PackageManager {
    /// Returns the package manager responsible for lockfile operations.
    pub fn lockfile_manager(&self) -> &PackageManager {
        match self {
            PackageManager::Aube { lockfile } => lockfile.as_ref(),
            PackageManager::Nub { lockfile } => lockfile.as_ref(),
            other => other,
        }
    }

    /// Whether this package manager uses a pnpm-family lockfile.
    pub fn is_pnpm_family(&self) -> bool {
        matches!(
            self.lockfile_manager(),
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9
        )
    }

    /// Re-resolves the underlying lockfile manager for wrapper managers from
    /// disk. No-op for other variants. Call after daemon proto round-trips that
    /// cannot carry the underlying lockfile type.
    pub fn with_resolved_nub_lockfile(self, repo_root: &AbsoluteSystemPath) -> Self {
        match self {
            PackageManager::Aube { .. } => PackageManager::Aube {
                lockfile: Box::new(aube::underlying_lockfile_manager(repo_root)),
            },
            PackageManager::Nub { .. } => PackageManager::Nub {
                lockfile: Box::new(nub::underlying_lockfile_manager(repo_root)),
            },
            other => other,
        }
    }

    pub fn supported_managers() -> &'static [Self] {
        [
            Self::Npm,
            Self::Pnpm9,
            Self::Pnpm,
            Self::Pnpm6,
            Self::Yarn,
            Self::Berry,
            Self::Bun,
            Self::Vlt,
        ]
        .as_slice()
    }

    pub fn name(&self) -> &'static str {
        match self {
            PackageManager::Berry => "berry",
            PackageManager::Npm => "npm",
            PackageManager::Pnpm => "pnpm",
            PackageManager::Pnpm6 => "pnpm6",
            PackageManager::Pnpm9 => "pnpm9",
            PackageManager::Yarn => "yarn",
            PackageManager::Bun => "bun",
            PackageManager::Vlt => "vlt",
            PackageManager::Nub { .. } => "nub",
            PackageManager::Aube { .. } => "aube",
        }
    }

    pub fn command(&self) -> &'static str {
        match self {
            PackageManager::Npm => "npm",
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => "pnpm",
            PackageManager::Yarn | PackageManager::Berry => "yarn",
            PackageManager::Bun => "bun",
            PackageManager::Vlt => "vlt",
            PackageManager::Nub { .. } => "nub",
            PackageManager::Aube { .. } => "aube",
        }
    }

    /// Returns the set of globs for the workspace.
    pub fn get_workspace_globs(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<WorkspaceGlobs, Error> {
        let (inclusions, mut exclusions) =
            self.get_configured_workspace_globs(root_path, repo_files)?;
        exclusions.extend(self.get_default_exclusions());

        // Yarn appends node_modules to every other glob specified
        if *self == PackageManager::Yarn {
            inclusions
                .iter()
                .for_each(|inclusion| exclusions.push(format!("{inclusion}/node_modules/**")));
        }

        let globs = repo_files.workspace_globs(inclusions, exclusions)?;
        Ok(globs)
    }

    pub fn get_default_exclusions(&self) -> impl Iterator<Item = String> {
        let ignores = match self {
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => {
                pnpm::get_default_exclusions()
            }
            PackageManager::Npm
            | PackageManager::Vlt
            | PackageManager::Nub { .. }
            | PackageManager::Aube { .. } => ["**/node_modules/**"].as_slice(),
            PackageManager::Bun => ["**/node_modules", "**/.git"].as_slice(),
            PackageManager::Berry => ["**/node_modules", "**/.git", "**/.yarn"].as_slice(),
            PackageManager::Yarn => [].as_slice(), // yarn does its own handling above
        };
        ignores.iter().map(|s| s.to_string())
    }

    fn get_configured_workspace_globs(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<(Vec<String>, Vec<String>), Error> {
        let globs = match self {
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => {
                // Make sure to convert this to a missing workspace error
                // so we can catch it in the case of single package mode.
                pnpm::get_configured_workspace_globs(root_path, repo_files)
                    .ok_or_else(|| Error::Workspace(MissingWorkspaceError::from(self.clone())))?
            }
            PackageManager::Berry
            | PackageManager::Npm
            | PackageManager::Yarn
            | PackageManager::Bun => {
                let package_json_text =
                    fs::read_to_string(self.workspace_glob_source(root_path, repo_files))?;
                let package_json: PackageJsonWorkspaces = serde_json::from_str(&package_json_text)
                    .map_err(|_| Error::Workspace(MissingWorkspaceError::from(self.clone())))?;

                if package_json.workspaces.as_ref().is_empty() {
                    return Err(MissingWorkspaceError::from(self.clone()).into());
                } else {
                    package_json.workspaces.into()
                }
            }
            PackageManager::Vlt => vlt::get_configured_workspaces(root_path, repo_files)?
                .map(|workspaces| workspaces.globs)
                .filter(|globs| !globs.is_empty())
                .ok_or_else(|| Error::Workspace(MissingWorkspaceError::from(self.clone())))?,
            PackageManager::Nub { lockfile } => {
                if lockfile.is_pnpm_family()
                    && root_path
                        .join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                {
                    pnpm::get_configured_workspace_globs(root_path, repo_files).ok_or_else(
                        || Error::Workspace(MissingWorkspaceError::from(self.clone())),
                    )?
                } else {
                    let package_json_text =
                        fs::read_to_string(root_path.join_component("package.json"))?;
                    let package_json: PackageJsonWorkspaces =
                        serde_json::from_str(&package_json_text).map_err(|_| {
                            Error::Workspace(MissingWorkspaceError::from(self.clone()))
                        })?;

                    if package_json.workspaces.as_ref().is_empty() {
                        return Err(MissingWorkspaceError::from(self.clone()).into());
                    } else {
                        package_json.workspaces.into()
                    }
                }
            }
            PackageManager::Aube { lockfile } => {
                if root_path
                    .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                    .exists()
                {
                    pnpm::get_configured_workspace_globs_from_path(
                        root_path,
                        aube::WORKSPACE_CONFIGURATION_PATH,
                        repo_files,
                    )
                    .ok_or_else(|| Error::Workspace(MissingWorkspaceError::from(self.clone())))?
                } else if lockfile.is_pnpm_family()
                    && root_path
                        .join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                {
                    pnpm::get_configured_workspace_globs(root_path, repo_files).ok_or_else(
                        || Error::Workspace(MissingWorkspaceError::from(self.clone())),
                    )?
                } else {
                    let package_json_text =
                        fs::read_to_string(root_path.join_component("package.json"))?;
                    let package_json: PackageJsonWorkspaces =
                        serde_json::from_str(&package_json_text).map_err(|_| {
                            Error::Workspace(MissingWorkspaceError::from(self.clone()))
                        })?;

                    if package_json.workspaces.as_ref().is_empty() {
                        return Err(MissingWorkspaceError::from(self.clone()).into());
                    } else {
                        package_json.workspaces.into()
                    }
                }
            }
        };

        // Normalize globs by stripping leading "./" since paths are relative to the
        // root anyway and other parts of the codebase don't include the "./"
        // prefix. See https://github.com/vercel/turborepo/issues/8599
        let (inclusions, exclusions) = globs.into_iter().partition_map(|glob| {
            if let Some(exclusion) = glob.strip_prefix('!') {
                let exclusion = exclusion.strip_prefix("./").unwrap_or(exclusion);
                Either::Right(exclusion.to_string())
            } else {
                let glob = glob.strip_prefix("./").unwrap_or(&glob);
                Either::Left(glob.to_string())
            }
        });

        Ok((inclusions, exclusions))
    }

    pub fn workspace_glob_source(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> AbsoluteSystemPathBuf {
        let source = match self {
            // vlt takes its workspaces from the first of three files that
            // declares them
            PackageManager::Vlt => vlt::get_configured_workspaces(root_path, repo_files)
                .ok()
                .flatten()
                .map(|workspaces| workspaces.source),
            _ => None,
        };
        root_path.join_component(
            source
                .or(self.workspace_configuration_path())
                .unwrap_or("package.json"),
        )
    }

    /// The files of `workspace_membership_paths` that this repository's
    /// install reads, for a copy of the repository to carry along.
    pub fn workspace_configuration_paths(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<Vec<&'static str>, Error> {
        let mut paths: Vec<_> = self.workspace_configuration_path().into_iter().collect();
        if matches!(self, PackageManager::Vlt)
            && let Some(workspaces) = vlt::get_configured_workspaces(root_path, repo_files)?
            && workspaces.source == pnpm::WORKSPACE_CONFIGURATION_PATH
        {
            paths.push(workspaces.source);
        }
        Ok(paths)
    }

    /// Every file besides the package manifests that can change which
    /// packages the repository has.
    pub fn workspace_membership_paths(&self) -> Vec<&'static str> {
        let mut paths: Vec<_> = self.workspace_configuration_path().into_iter().collect();
        if matches!(self, PackageManager::Vlt) {
            // read when neither vlt.json nor package.json declares workspaces
            paths.push(pnpm::WORKSPACE_CONFIGURATION_PATH);
        }
        paths
    }

    /// Whether an install needs every workspace a `devDependencies` entry
    /// names to be part of the project. A frozen install with bun or vlt
    /// fails on a manifest that names a workspace that is not there, and vlt
    /// has no install mode that skips `devDependencies` at all, so a copy of
    /// the repository without those workspaces must not name them.
    pub fn requires_dev_workspaces_on_install(&self) -> bool {
        matches!(
            self.lockfile_manager(),
            PackageManager::Bun | PackageManager::Vlt
        )
    }

    /// Try to extract the package manager from package.json.
    /// Package Manager will be read from package.json only using the file
    /// system if the version is a URL and we need to invoke the binary it
    /// points to for version information.
    pub fn get_package_manager(
        repo_root: &AbsoluteSystemPath,
        package_json: &PackageJson,
    ) -> Result<Self, Error> {
        Self::read_package_manager(repo_root, package_json).map(|info| info.manager)
    }

    fn read_package_manager<'a>(
        repo_root: &AbsoluteSystemPath,
        pkg: &'a PackageJson,
    ) -> Result<PackageManagerInfo<'a>, Error> {
        let Some(package_manager) = &pkg.package_manager else {
            return Self::read_dev_engines_package_manager(repo_root, pkg);
        };

        let spec = Self::parse_package_manager_spec(package_manager)?;
        // if version is a https attempt to check that instead
        if spec.version.starts_with("http") {
            let manager = match spec.family {
                Family::Aube => PackageManager::Aube {
                    lockfile: Box::new(aube::underlying_lockfile_manager(repo_root)),
                },
                Family::Npm => PackageManager::Npm,
                Family::Bun => PackageManager::Bun,
                Family::Vlt => PackageManager::Vlt,
                Family::Nub => PackageManager::Nub {
                    lockfile: Box::new(nub::underlying_lockfile_manager(repo_root)),
                },
                Family::Yarn => YarnDetector::new(repo_root)
                    .next()
                    .ok_or_else(|| Error::MissingPackageManager)??,
                Family::Pnpm => PnpmDetector::new(repo_root)
                    .next()
                    .ok_or_else(|| Error::MissingPackageManager)??,
            };
            Ok(PackageManagerInfo {
                manager,
                declared_version: None,
            })
        } else {
            let version = spec.version.parse().map_err(|err: SemverError| {
                let (span, text) = package_manager.span_and_text("package.json");
                Error::InvalidVersion {
                    explanation: err.to_string(),
                    span,
                    text,
                }
            })?;
            let manager =
                Self::package_manager_from_family_and_version(repo_root, spec.family, &version)?;
            Ok(PackageManagerInfo {
                manager,
                declared_version: Some(spec.version),
            })
        }
    }

    fn read_dev_engines_package_manager<'a>(
        repo_root: &AbsoluteSystemPath,
        pkg: &'a PackageJson,
    ) -> Result<PackageManagerInfo<'a>, Error> {
        let Some(dev_engines) = &pkg.dev_engines else {
            return Err(Error::MissingPackageManager);
        };
        let Some(dev_engines_obj) = dev_engines.as_object() else {
            return Err(Self::invalid_dev_engines_package_manager_at(
                dev_engines,
                &[],
                "`devEngines` must be an object containing `packageManager`",
            ));
        };
        let Some(package_manager) = dev_engines_obj.get("packageManager") else {
            return Err(Error::MissingPackageManager);
        };
        let (family, version) = parse_entry(package_manager)
            .and_then(|entry| entry.version().map(|version| (entry.family, version)))
            .map_err(|err| {
                let message = match err {
                    EntryError::ExpectedObject => "`devEngines.packageManager` must be an object",
                    EntryError::MissingName => {
                        // An empty object has a distinct legacy diagnostic on the property key.
                        let message = if package_manager
                            .as_object()
                            .is_some_and(|obj| obj.is_empty())
                        {
                            "expected `{ \"name\": \"pnpm\", \"version\": \"9.12.3\" }`"
                        } else {
                            "`devEngines.packageManager.name` is required"
                        };
                        return Self::invalid_dev_engines_package_manager_key_at(
                            dev_engines,
                            &["packageManager"],
                            message,
                        );
                    }
                    EntryError::NameNotString => {
                        "`devEngines.packageManager.name` must be a string"
                    }
                    EntryError::EmptyName => "`devEngines.packageManager.name` must not be empty",
                    EntryError::NameWhitespace => {
                        "`devEngines.packageManager.name` must not contain leading or trailing \
                         whitespace"
                    }
                    EntryError::UnknownName => {
                        "`devEngines.packageManager.name` must be one of `npm`, `pnpm`, `yarn`, \
                         `bun`, `vlt`, `nub`, or `aube`"
                    }
                    EntryError::VersionNotString => {
                        "`devEngines.packageManager.version` must be a string"
                    }
                };
                match err.field() {
                    Some(field) => Self::invalid_dev_engines_package_manager_at(
                        dev_engines,
                        &["packageManager", field],
                        message,
                    ),
                    None => Self::invalid_dev_engines_package_manager_at(
                        dev_engines,
                        &["packageManager"],
                        message,
                    ),
                }
            })?;
        // Graph discovery still requires a version and deliberately ignores onFail.
        let Some(version) = version else {
            return Err(Self::invalid_dev_engines_package_manager_key_at(
                dev_engines,
                &["packageManager"],
                "`devEngines.packageManager.version` is required",
            ));
        };
        if version.is_empty() {
            return Err(Self::invalid_dev_engines_package_manager_at(
                dev_engines,
                &["packageManager", "version"],
                "`devEngines.packageManager.version` must not be empty",
            ));
        }
        if version.trim() != version {
            return Err(Self::invalid_dev_engines_package_manager_at(
                dev_engines,
                &["packageManager", "version"],
                "`devEngines.packageManager.version` must not contain leading or trailing \
                 whitespace",
            ));
        }
        // Per the devEngines spec, `packageManager.version` is a semver RANGE
        // (https://nodejs.org/api/packages.html#packagemanager), not a single
        // pinned version. We accept ranges only when they target a single major:
        // the declaration is still explicit enough to validate against the
        // repository lockfile instead of silently inferring intent.
        let range = node_semver::Range::parse(version).map_err(|err: SemverError| {
            Self::invalid_dev_engines_package_manager_at(
                dev_engines,
                &["packageManager", "version"],
                format!(
                    "`devEngines.packageManager.version` must be a valid semantic version range: \
                     {err}"
                ),
            )
        })?;
        let compatibility_version =
            Self::package_manager_range_min_version(version, &range, dev_engines)?;
        let manager = Self::package_manager_from_family_and_version(
            repo_root,
            family,
            &compatibility_version,
        )?;
        Self::validate_package_manager_lockfile_match(repo_root, &manager, dev_engines)?;

        Ok(PackageManagerInfo {
            manager,
            declared_version: Some(version),
        })
    }

    fn package_manager_range_min_version(
        raw_range: &str,
        range: &node_semver::Range,
        span_source: &Spanned<serde_json::Value>,
    ) -> Result<Version, Error> {
        let min_version = Self::range_min_version(range, span_source)?;
        let major = min_version.major;

        for disjunct in raw_range.split("||") {
            let disjunct_range =
                node_semver::Range::parse(disjunct.trim()).map_err(|err: SemverError| {
                    Self::invalid_dev_engines_package_manager_at(
                        span_source,
                        &["packageManager", "version"],
                        format!(
                            "`devEngines.packageManager.version` must be a valid semantic version \
                             range: {err}"
                        ),
                    )
                })?;
            let disjunct_min_version = Self::range_min_version(&disjunct_range, span_source)?;
            if disjunct_min_version.major != major
                || Self::range_allows_next_major(
                    &disjunct_range,
                    disjunct_min_version.major,
                    span_source,
                )?
            {
                return Err(Self::invalid_dev_engines_package_manager_at(
                    span_source,
                    &["packageManager", "version"],
                    "`devEngines.packageManager.version` must only allow versions within one \
                     major version",
                ));
            }
        }

        Ok(min_version)
    }

    fn range_min_version(
        range: &node_semver::Range,
        span_source: &Spanned<serde_json::Value>,
    ) -> Result<Version, Error> {
        range.min_version().ok_or_else(|| {
            Self::invalid_dev_engines_package_manager_at(
                span_source,
                &["packageManager", "version"],
                "`devEngines.packageManager.version` must admit at least one version",
            )
        })
    }

    fn range_allows_next_major(
        range: &node_semver::Range,
        major: u64,
        span_source: &Spanned<serde_json::Value>,
    ) -> Result<bool, Error> {
        let next_major = major.checked_add(1).ok_or_else(|| {
            Self::invalid_dev_engines_package_manager_at(
                span_source,
                &["packageManager", "version"],
                "`devEngines.packageManager.version` major version is too large",
            )
        })?;
        let next_major = format!("{next_major}.0.0")
            .parse()
            .map_err(|err: SemverError| {
                Self::invalid_dev_engines_package_manager_at(
                    span_source,
                    &["packageManager", "version"],
                    format!(
                        "`devEngines.packageManager.version` must be a valid semantic version \
                         range: {err}"
                    ),
                )
            })?;

        Ok(range.satisfies(&next_major))
    }

    fn package_manager_from_family_and_version(
        repo_root: &AbsoluteSystemPath,
        family: Family,
        version: &Version,
    ) -> Result<Self, Error> {
        match family {
            Family::Aube => Ok(PackageManager::Aube {
                lockfile: Box::new(aube::underlying_lockfile_manager(repo_root)),
            }),
            Family::Npm => Ok(PackageManager::Npm),
            Family::Bun => Ok(PackageManager::Bun),
            Family::Vlt => Ok(PackageManager::Vlt),
            Family::Nub => Ok(PackageManager::Nub {
                lockfile: Box::new(nub::underlying_lockfile_manager(repo_root)),
            }),
            Family::Yarn => YarnDetector::detect_berry_or_yarn(version),
            Family::Pnpm => PnpmDetector::detect_pnpm6_or_pnpm(version),
        }
    }

    fn validate_package_manager_lockfile_match(
        repo_root: &AbsoluteSystemPath,
        declared: &Self,
        span_source: &Spanned<serde_json::Value>,
    ) -> Result<(), Error> {
        let detected = match Self::detect_package_manager(repo_root) {
            Ok(detected) => detected,
            Err(Error::NoPackageManager(_)) => return Ok(()),
            Err(err) => return Err(err),
        };

        if Self::same_lockfile_family(declared, &detected) {
            Ok(())
        } else {
            let (span, text) =
                Self::dev_engines_span_and_text(span_source, &["packageManager", "name"]);
            Err(Error::PackageManagerLockfileMismatch {
                declared: declared.command().to_string(),
                detected: detected.command().to_string(),
                span,
                text,
            })
        }
    }

    fn same_lockfile_family(left: &Self, right: &Self) -> bool {
        Self::same_concrete_lockfile_family(left.lockfile_manager(), right.lockfile_manager())
    }

    fn same_concrete_lockfile_family(left: &Self, right: &Self) -> bool {
        matches!(
            (left, right),
            (
                PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9,
                PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9
            ) | (PackageManager::Npm, PackageManager::Npm)
                | (PackageManager::Bun, PackageManager::Bun)
                | (PackageManager::Vlt, PackageManager::Vlt)
                | (PackageManager::Yarn, PackageManager::Yarn)
                | (PackageManager::Berry, PackageManager::Berry)
        )
    }

    fn invalid_dev_engines_package_manager_at(
        span_source: &Spanned<serde_json::Value>,
        path: &[&str],
        message: impl Into<String>,
    ) -> Error {
        let (span, text) = Self::dev_engines_span_and_text(span_source, path);
        Error::InvalidDevEnginesPackageManager {
            message: message.into(),
            span,
            text,
        }
    }

    fn invalid_dev_engines_package_manager_key_at(
        span_source: &Spanned<serde_json::Value>,
        path: &[&str],
        message: impl Into<String>,
    ) -> Error {
        let (span, text) = Self::dev_engines_key_span_and_text(span_source, path);
        Error::InvalidDevEnginesPackageManager {
            message: message.into(),
            span,
            text,
        }
    }

    fn dev_engines_key_span_and_text(
        span_source: &Spanned<serde_json::Value>,
        path: &[&str],
    ) -> (Option<SourceSpan>, NamedSource<String>) {
        let path_name = span_source
            .path
            .as_ref()
            .map_or("package.json", |path| path.as_ref());
        let Some(text) = span_source.text.as_ref() else {
            return span_source.span_and_text("package.json");
        };
        let Some(mut range) = span_source.range.clone() else {
            return span_source.span_and_text("package.json");
        };

        for (index, key) in path.iter().enumerate() {
            let Some(key_range) = Self::json_property_key_range(text, range.clone(), key) else {
                return span_source.span_and_text("package.json");
            };
            if index == path.len() - 1 {
                return (
                    Some(key_range.into()),
                    NamedSource::new(path_name, text.to_string()),
                );
            }

            let Some(value_range) = Self::json_property_value_range(text, range, key) else {
                return span_source.span_and_text("package.json");
            };
            range = value_range;
        }

        span_source.span_and_text("package.json")
    }

    fn dev_engines_span_and_text(
        span_source: &Spanned<serde_json::Value>,
        path: &[&str],
    ) -> (Option<SourceSpan>, NamedSource<String>) {
        let path_name = span_source
            .path
            .as_ref()
            .map_or("package.json", |path| path.as_ref());
        let Some(text) = span_source.text.as_ref() else {
            return span_source.span_and_text("package.json");
        };
        let Some(mut range) = span_source.range.clone() else {
            return span_source.span_and_text("package.json");
        };

        for key in path {
            let Some(nested_range) = Self::json_property_value_range(text, range, key) else {
                return span_source.span_and_text("package.json");
            };
            range = nested_range;
        }

        (
            Some(range.into()),
            NamedSource::new(path_name, text.to_string()),
        )
    }

    fn json_property_value_range(
        text: &str,
        containing_range: Range<usize>,
        key: &str,
    ) -> Option<Range<usize>> {
        let key_range = Self::json_property_key_range(text, containing_range.clone(), key)?;
        let mut cursor = key_range.end;
        let bytes = text.as_bytes();

        while cursor < containing_range.end && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b':') {
            return None;
        }
        cursor += 1;
        while cursor < containing_range.end && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }

        let value_end = Self::json_value_end(text, cursor, containing_range.end)?;
        Some(cursor..value_end)
    }

    fn json_property_key_range(
        text: &str,
        containing_range: Range<usize>,
        key: &str,
    ) -> Option<Range<usize>> {
        let pattern = format!("\"{key}\"");
        let search_text = text.get(containing_range.clone())?;
        let key_start = containing_range.start + search_text.find(&pattern)?;
        Some(key_start..key_start + pattern.len())
    }

    fn json_value_end(text: &str, start: usize, containing_end: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        match bytes.get(start)? {
            b'"' => Self::json_string_end(bytes, start, containing_end),
            b'{' => Self::json_bracketed_value_end(bytes, start, containing_end, b'{', b'}'),
            b'[' => Self::json_bracketed_value_end(bytes, start, containing_end, b'[', b']'),
            _ => {
                let mut end = start;
                while end < containing_end
                    && !matches!(bytes[end], b',' | b'}' | b']')
                    && !bytes[end].is_ascii_whitespace()
                {
                    end += 1;
                }
                (end > start).then_some(end)
            }
        }
    }

    fn json_string_end(bytes: &[u8], start: usize, containing_end: usize) -> Option<usize> {
        let mut cursor = start + 1;
        let mut escaped = false;
        while cursor < containing_end {
            let byte = bytes[cursor];
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                return Some(cursor + 1);
            }
            cursor += 1;
        }
        None
    }

    fn json_bracketed_value_end(
        bytes: &[u8],
        start: usize,
        containing_end: usize,
        open: u8,
        close: u8,
    ) -> Option<usize> {
        let mut cursor = start;
        let mut depth = 0usize;
        while cursor < containing_end {
            match bytes[cursor] {
                b'"' => cursor = Self::json_string_end(bytes, cursor, containing_end)? - 1,
                byte if byte == open => depth += 1,
                byte if byte == close => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(cursor + 1);
                    }
                }
                _ => {}
            }
            cursor += 1;
        }
        None
    }

    /// Try to detect package manager based on configuration files and binaries
    /// installed on the system.
    pub fn detect_package_manager(repo_root: &AbsoluteSystemPath) -> Result<Self, Error> {
        let native_aube =
            repo_root
                .join_component(aube::LOCKFILE)
                .exists()
                .then(|| PackageManager::Aube {
                    lockfile: Box::new(aube::underlying_lockfile_manager(repo_root)),
                });
        // nub is recognized ONLY through the `packageManager` field /
        // `devEngines.packageManager` (handled in `get_package_manager`), never
        // from the presence of its lockfile: nub is lockfile-compatible with
        // whatever the project already uses, so a file alone is not a reliable
        // nub signal. Lockfile parsing still happens once nub is detected via
        // the field — only name-based *detection* is excluded here.
        let detected_package_managers = native_aube
            .into_iter()
            .map(Ok)
            .chain(PnpmDetector::new(repo_root))
            .chain(NpmDetector::new(repo_root))
            .chain(YarnDetector::new(repo_root))
            .chain(BunDetector::new(repo_root))
            .chain(VltDetector::new(repo_root))
            .collect::<Result<Vec<_>, Error>>()?;

        match detected_package_managers.as_slice() {
            [] => Err(NoPackageManager.into()),
            [package_manager] => Ok(package_manager.clone()),
            _ => {
                let managers = detected_package_managers
                    .iter()
                    .map(|mgr| mgr.name().to_string())
                    .collect();
                Err(Error::MultiplePackageManagers { managers })
            }
        }
    }

    /// Same resolution as [`Self::read_or_detect_package_manager`], including
    /// the raw declaration retained at validation success.
    pub fn read_or_detect_package_manager_info<'a>(
        package_json: &'a PackageJson,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<PackageManagerInfo<'a>, Error> {
        Self::read_package_manager(repo_root, package_json).or_else(|err| match err {
            Error::NoPackageManager(_)
            | Error::InvalidPackageManager { .. }
            | Error::InvalidVersion { .. } => {
                Self::detect_package_manager(repo_root).map(|manager| PackageManagerInfo {
                    manager,
                    declared_version: None,
                })
            }
            err => Err(err),
        })
    }

    /// Try to extract package manager from package.json, otherwise detect based
    /// on configuration files and binaries installed on the system
    pub fn read_or_detect_package_manager(
        package_json: &PackageJson,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<Self, Error> {
        Self::read_or_detect_package_manager_info(package_json, repo_root).map(|info| info.manager)
    }

    pub fn parse_package_manager_string(manager: &Spanned<String>) -> Result<(&str, &str), Error> {
        Self::parse_package_manager_spec(manager).map(|spec| (spec.name, spec.version))
    }

    fn parse_package_manager_spec(manager: &Spanned<String>) -> Result<Spec<'_>, Error> {
        let spec = parse_spec(manager);
        // Most invocations have a plain numeric version here. Avoid compiling
        // the Unicode regex (including its large digit tables) on the startup
        // path. This accepts only a subset of the legacy pattern; everything
        // else still goes through it, preserving validation and diagnostics.
        if let Ok(spec) = spec {
            let mut components = spec.version.split('.');
            let numeric = |part: Option<&str>| {
                part.is_some_and(|part| {
                    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                })
            };
            if numeric(components.next())
                && numeric(components.next())
                && numeric(components.next())
                && components.next().is_none()
            {
                return Ok(spec);
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "family names and version grammar are static"
        )]
        static PACKAGE_MANAGER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
            let families = Family::ALL.into_iter().map(Family::name).join("|");
            Regex::new(&format!(
                r"\A(?P<manager>{families})@(?P<version>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?|https?://\S+)\z"
            ))
            .expect("valid package manager pattern")
        });
        if let Ok(spec) = spec
            && PACKAGE_MANAGER_PATTERN.is_match(manager)
        {
            Ok(spec)
        } else {
            let (span, text) = manager.span_and_text("package.json");
            Err(Error::InvalidPackageManager {
                pattern: PACKAGE_MANAGER_PATTERN.to_string(),
                span,
                text,
            })
        }
    }

    pub fn get_package_jsons(
        &self,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<impl Iterator<Item = AbsoluteSystemPathBuf> + use<>, Error> {
        let globs = self.get_workspace_globs(repo_root, repo_files)?;
        Ok(globs.get_package_jsons(repo_root)?)
    }

    pub fn lockfile_name(&self) -> &'static str {
        match self {
            PackageManager::Npm => npm::LOCKFILE,
            PackageManager::Bun => bun::LOCKFILE,
            PackageManager::Vlt => vlt::LOCKFILE,
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => pnpm::LOCKFILE,
            PackageManager::Yarn | PackageManager::Berry => yarn::LOCKFILE,
            PackageManager::Aube { lockfile } => lockfile.lockfile_name(),
            // nub uses the lockfile of whichever package manager the project
            // already uses; delegate to the resolved underlying manager.
            PackageManager::Nub { lockfile } => lockfile.lockfile_name(),
        }
    }

    pub fn workspace_configuration_path(&self) -> Option<&'static str> {
        match self {
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => {
                Some(pnpm::WORKSPACE_CONFIGURATION_PATH)
            }
            PackageManager::Nub { lockfile } if lockfile.is_pnpm_family() => {
                Some(pnpm::WORKSPACE_CONFIGURATION_PATH)
            }
            PackageManager::Aube { .. } => Some(aube::WORKSPACE_CONFIGURATION_PATH),
            PackageManager::Vlt => Some(vlt::WORKSPACE_CONFIGURATION_PATH),
            PackageManager::Npm
            | PackageManager::Berry
            | PackageManager::Yarn
            | PackageManager::Bun
            // nub with a non-pnpm underlying lockfile reads `workspaces` from package.json.
            | PackageManager::Nub { .. } => None,
        }
    }

    #[tracing::instrument(skip(self, root_package_json, repo_files))]
    pub fn read_lockfile(
        &self,
        root_path: &AbsoluteSystemPath,
        root_package_json: &PackageJson,
        repo_files: &RepoFiles,
    ) -> Result<Box<dyn Lockfile>, Error> {
        if let PackageManager::Nub { lockfile } = self {
            if lockfile.is_pnpm_family()
                && let Some(native_lockfile) = nub::native_lockfile_path(root_path)
            {
                let contents = native_lockfile.read_bounded(MAX_METADATA_FILE_BYTES)?;
                return lockfile.parse_lockfile(root_package_json, &contents, None);
            }
            return lockfile.read_lockfile(root_path, root_package_json, repo_files);
        }
        if let PackageManager::Aube { lockfile } = self {
            let native_lockfile = root_path.join_component(aube::LOCKFILE);
            if native_lockfile.exists() {
                let contents = native_lockfile.read_bounded(MAX_METADATA_FILE_BYTES)?;
                return lockfile.parse_lockfile(root_package_json, &contents, None);
            }
            return lockfile.read_lockfile(root_path, root_package_json, repo_files);
        }

        // For pnpm, check if per-workspace lockfiles are configured
        if matches!(
            self,
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9
        ) && let Some(lockfile) =
            self.try_read_pnpm_per_workspace_lockfiles(root_path, root_package_json, repo_files)?
        {
            return Ok(lockfile);
        }

        let lockfile_path = self.lockfile_path(root_path);
        let contents = lockfile_path
            .read_bounded(MAX_METADATA_FILE_BYTES)
            .map_err(|_| Error::LockfileMissing(lockfile_path.clone()))?;

        // Read .yarnrc.yml for Berry to get catalog information
        let yarnrc = if matches!(self, PackageManager::Berry) {
            Some(yarnrc::YarnRc::from_file(root_path)?)
        } else {
            None
        };

        self.parse_lockfile(root_package_json, &contents, yarnrc)
    }

    #[tracing::instrument(skip(self, root_package_json, contents, yarnrc))]
    pub fn parse_lockfile(
        &self,
        root_package_json: &PackageJson,
        contents: &[u8],
        yarnrc: Option<yarnrc::YarnRc>,
    ) -> Result<Box<dyn Lockfile>, Error> {
        Ok(match self {
            PackageManager::Npm => Box::new(turborepo_lockfiles::NpmLockfile::load(contents)?),
            PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => {
                Box::new(turborepo_lockfiles::PnpmLockfile::from_bytes(contents)?)
            }
            PackageManager::Yarn => {
                Box::new(turborepo_lockfiles::Yarn1Lockfile::from_bytes(contents)?)
            }
            PackageManager::Bun => {
                Box::new(turborepo_lockfiles::BunLockfile::from_bytes(contents)?)
            }
            PackageManager::Vlt => Box::new(turborepo_lockfiles::VltLockfile::load(contents)?),
            PackageManager::Berry => {
                // Take ownership of yarnrc fields to avoid cloning
                let (catalog, catalogs, package_extensions) = yarnrc
                    .map(|y| (y.catalog, y.catalogs, y.package_extensions))
                    .unwrap_or((None, None, None));

                let manifest = turborepo_lockfiles::BerryManifest::new(
                    root_package_json
                        .resolutions
                        .iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), v.clone())),
                    catalog,
                    catalogs,
                )
                .with_package_extensions(
                    package_extensions
                        .into_iter()
                        .flatten()
                        .map(|(selector, extension)| {
                            (selector, extension.dependencies.unwrap_or_default())
                        }),
                );
                Box::new(turborepo_lockfiles::BerryLockfile::load(
                    contents,
                    Some(manifest),
                )?)
            }
            // nub delegates to the parser of the lockfile actually present.
            PackageManager::Nub { lockfile } | PackageManager::Aube { lockfile } => {
                return lockfile.parse_lockfile(root_package_json, contents, yarnrc);
            }
        })
    }

    pub fn prune_patched_packages<R: AsRef<RelativeUnixPath>>(
        &self,
        package_json: &PackageJson,
        patches: &[R],
        repo_root: &AbsoluteSystemPath,
    ) -> PackageJson {
        match self {
            PackageManager::Berry => yarn::prune_patches(package_json, patches),
            PackageManager::Pnpm9 | PackageManager::Pnpm6 | PackageManager::Pnpm => {
                pnpm::prune_patches(package_json, patches, repo_root)
            }
            PackageManager::Bun => bun::prune_patches(package_json, patches),
            PackageManager::Npm => npm::prune_patches(package_json, patches),
            PackageManager::Yarn => unreachable!("yarn 1 doesn't have a concept of patches"),
            PackageManager::Vlt => unreachable!("vlt doesn't have a concept of patches"),
            // nub delegates patch pruning to the underlying package manager.
            PackageManager::Nub { lockfile } | PackageManager::Aube { lockfile } => {
                lockfile.prune_patched_packages(package_json, patches, repo_root)
            }
        }
    }

    /// When pnpm is configured with `shared-workspace-lockfile=false`, each
    /// workspace gets its own `pnpm-lock.yaml`. This method reads and
    /// merges them into a single lockfile. Returns `None` if shared
    /// lockfile mode is active (the default).
    #[expect(
        clippy::expect_used,
        reason = "workspace package.json paths have parents inside the repository"
    )]
    fn try_read_pnpm_per_workspace_lockfiles(
        &self,
        root_path: &AbsoluteSystemPath,
        _root_package_json: &PackageJson,
        repo_files: &RepoFiles,
    ) -> Result<Option<Box<dyn Lockfile>>, Error> {
        let npmrc = npmrc::NpmRc::from_file(root_path)
            .inspect_err(|e| tracing::debug!("unable to read npmrc: {e}"))
            .unwrap_or_default();

        // shared-workspace-lockfile defaults to true
        if npmrc.shared_workspace_lockfile != Some(false) {
            return Ok(None);
        }

        tracing::debug!(
            "shared-workspace-lockfile=false detected, reading per-workspace lockfiles"
        );

        let lockfile_name = self.lockfile_name();
        let root_lockfile_path = root_path.join_component(lockfile_name);
        let root_contents = root_lockfile_path
            .read_bounded(MAX_METADATA_FILE_BYTES)
            .map_err(|_| Error::LockfileMissing(root_lockfile_path.clone()))?;

        let mut lockfile = turborepo_lockfiles::PnpmLockfile::from_bytes(&root_contents)?;

        // Discover workspace directories by finding all package.json files
        let globs = self.get_workspace_globs(root_path, repo_files)?;
        let workspace_package_jsons: Vec<_> = globs.get_package_jsons(root_path)?.collect();

        let mut workspace_lockfile_data: Vec<(String, Vec<u8>)> = Vec::new();
        for pkg_json_path in &workspace_package_jsons {
            let ws_dir = pkg_json_path.parent().expect("package.json has parent dir");
            let ws_lockfile_path = ws_dir.join_component(lockfile_name);
            if ws_lockfile_path.exists() {
                let relative_path = root_path
                    .anchor(ws_dir)
                    .expect("workspace is under repo root");
                let unix_path = relative_path.to_unix();
                let bytes = ws_lockfile_path
                    .read_bounded(MAX_METADATA_FILE_BYTES)
                    .map_err(|e| {
                        tracing::warn!(
                            "Failed to read per-workspace lockfile at {}: {}",
                            ws_lockfile_path,
                            e
                        );
                        Error::Io(std::io::Error::other(format!(
                            "Failed to read {ws_lockfile_path}"
                        )))
                    })?;
                workspace_lockfile_data.push((unix_path.to_string(), bytes));
            }
        }

        let refs: Vec<(&str, &[u8])> = workspace_lockfile_data
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        lockfile.merge_per_workspace_lockfiles(&refs)?;

        Ok(Some(Box::new(lockfile)))
    }

    pub fn lockfile_path(&self, turbo_root: &AbsoluteSystemPath) -> AbsoluteSystemPathBuf {
        if matches!(self, PackageManager::Nub { lockfile } if lockfile.is_pnpm_family())
            && let Some(native_lockfile) = nub::native_lockfile_path(turbo_root)
        {
            return native_lockfile;
        }
        if matches!(self, PackageManager::Aube { .. })
            && turbo_root.join_component(aube::LOCKFILE).exists()
        {
            return turbo_root.join_component(aube::LOCKFILE);
        }

        turbo_root.join_component(self.lockfile_name())
    }

    pub fn arg_separator(&self, user_args: &[impl AsRef<str>]) -> Option<&str> {
        match self {
            PackageManager::Yarn | PackageManager::Bun => {
                // Yarn and bun warn and swallows a "--" token. If the user is passing "--", we
                // need to prepend our own so that the user's doesn't get
                // swallowed. If they are not passing their own, we don't need
                // the "--" token and can avoid the warning.
                if user_args.iter().any(|arg| arg.as_ref() == "--") {
                    Some("--")
                } else {
                    None
                }
            }
            // vlt reads unknown flags as its own, so script arguments always
            // go after a `--`.
            PackageManager::Npm | PackageManager::Pnpm6 | PackageManager::Vlt => Some("--"),
            // nub has a pnpm-compatible CLI, which forwards script arguments
            // without needing a `--` separator.
            PackageManager::Pnpm
            | PackageManager::Pnpm9
            | PackageManager::Berry
            | PackageManager::Nub { .. }
            | PackageManager::Aube { .. } => None,
        }
    }

    /// Returns whether or not the package manager will select a package in the
    /// workspace as a dependency if the `workspace:` protocol isn't used.
    /// For example if a package in the workspace has `"lib": "1.2.3"` and
    /// there's a package in the workspace with the name of `lib` and
    /// version `1.2.3` if this is true, then the local `lib` package will
    /// be used where `false` would use a `lib` package from the registry.
    #[expect(
        clippy::expect_used,
        reason = "only pnpm variants are converted to PnpmVersion"
    )]
    pub fn link_workspace_packages(
        &self,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> bool {
        match self {
            PackageManager::Berry => berry::link_workspace_packages(repo_root),
            PackageManager::Pnpm9 | PackageManager::Pnpm | PackageManager::Pnpm6 => {
                let pnpm_version = pnpm::PnpmVersion::try_from(self)
                    .expect("attempted to extract pnpm version from non-pnpm package manager");
                pnpm::link_workspace_packages(pnpm_version, repo_root, repo_files)
            }
            // vlt links a workspace named by a plain range its version satisfies.
            PackageManager::Yarn
            | PackageManager::Bun
            | PackageManager::Npm
            | PackageManager::Vlt => true,
            // nub links a local workspace package for a bare version specifier
            // (e.g. `"@repo/ui": "*"`), like npm/yarn/bun and unlike pnpm. It
            // does not require the `workspace:` protocol. Delegating to the
            // underlying lockfile format (pnpm) would default this to false and
            // drop every internal workspace edge declared without `workspace:`,
            // so resolve it from nub's own behavior instead.
            PackageManager::Nub { .. } => true,
            PackageManager::Aube { lockfile } => match lockfile.as_ref() {
                PackageManager::Pnpm9 | PackageManager::Pnpm | PackageManager::Pnpm6 => {
                    let pnpm_version = pnpm::PnpmVersion::try_from(lockfile.as_ref())
                        .expect("attempted to extract pnpm version from non-pnpm package manager");
                    if repo_root
                        .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                    {
                        pnpm::link_workspace_packages_from_path(
                            pnpm_version,
                            repo_root,
                            aube::WORKSPACE_CONFIGURATION_PATH,
                            repo_files,
                        )
                    } else {
                        lockfile.link_workspace_packages(repo_root, repo_files)
                    }
                }
                _ => lockfile.link_workspace_packages(repo_root, repo_files),
            },
        }
    }

    /// Read catalog definitions from the package manager's configuration:
    /// pnpm-workspace.yaml for pnpm, vlt.json for vlt.
    pub fn read_catalogs(
        &self,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Option<pnpm::PnpmCatalogs> {
        match self.lockfile_manager() {
            PackageManager::Vlt => vlt::read_catalogs(repo_root),
            PackageManager::Pnpm9 | PackageManager::Pnpm | PackageManager::Pnpm6 => {
                if matches!(self, PackageManager::Aube { .. })
                    && repo_root
                        .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                {
                    pnpm::read_catalogs_from_path(
                        repo_root,
                        aube::WORKSPACE_CONFIGURATION_PATH,
                        repo_files,
                    )
                } else {
                    pnpm::read_catalogs(repo_root, repo_files)
                }
            }
            // Berry catalogs are handled during lockfile parsing, not here.
            // Bun catalogs are handled during lockfile parsing, not here.
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::discovery::{
        LocalPackageDiscoveryBuilder, PackageDiscovery, PackageDiscoveryBuilder,
    };

    struct TestCase {
        name: String,
        package_manager: Spanned<String>,
        expected_manager: String,
        expected_version: String,
        expected_error: bool,
    }

    const COREPACK_HASHED_YARN: &str =
        "yarn@3.2.3+sha224.953c8233f7a92884eee2de69a1b92d1f2ec1655e66d08071ba9a02fa";
    const COREPACK_HASHED_YARN_VERSION: &str =
        "3.2.3+sha224.953c8233f7a92884eee2de69a1b92d1f2ec1655e66d08071ba9a02fa";

    fn repo_root() -> AbsoluteSystemPathBuf {
        let cwd = AbsoluteSystemPathBuf::cwd().unwrap();
        for ancestor in cwd.ancestors() {
            if ancestor.join_component(".git").exists() {
                return ancestor.to_owned();
            }
        }
        panic!("Couldn't find Turborepo root from {cwd}");
    }

    fn package_json(value: serde_json::Value) -> PackageJson {
        PackageJson::from_value(value).unwrap()
    }

    fn dev_engines_package_manager(
        name: serde_json::Value,
        version: serde_json::Value,
    ) -> PackageJson {
        package_json(json!({
            "devEngines": {
                "packageManager": {
                    "name": name,
                    "version": version
                }
            }
        }))
    }

    fn temp_repo_root() -> Result<(TempDir, AbsoluteSystemPathBuf), Error> {
        let dir = TempDir::new()?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?.to_owned();
        Ok((dir, repo_root))
    }

    #[test]
    fn test_get_package_jsons() {
        let root = repo_root();
        let examples = root.join_component("examples");

        let with_yarn = examples.join_component("with-yarn");
        let with_yarn_expected: HashSet<AbsoluteSystemPathBuf> = HashSet::from_iter([
            with_yarn.join_components(&["apps", "docs", "package.json"]),
            with_yarn.join_components(&["apps", "web", "package.json"]),
            with_yarn.join_components(&["packages", "eslint-config", "package.json"]),
            with_yarn.join_components(&["packages", "typescript-config", "package.json"]),
            with_yarn.join_components(&["packages", "ui", "package.json"]),
        ]);
        for mgr in &[
            PackageManager::Berry,
            PackageManager::Yarn,
            PackageManager::Npm,
            PackageManager::Bun,
            PackageManager::Vlt,
        ] {
            let found = mgr
                .get_package_jsons(&with_yarn, &RepoFiles::new())
                .unwrap();
            let found: HashSet<AbsoluteSystemPathBuf> = HashSet::from_iter(found);
            assert_eq!(found, with_yarn_expected);
        }

        let basic = examples.join_component("basic");
        let mut basic_expected = Vec::from_iter([
            basic.join_components(&["apps", "docs", "package.json"]),
            basic.join_components(&["apps", "web", "package.json"]),
            basic.join_components(&["packages", "eslint-config", "package.json"]),
            basic.join_components(&["packages", "typescript-config", "package.json"]),
            basic.join_components(&["packages", "ui", "package.json"]),
        ]);
        basic_expected.sort();
        for mgr in &[PackageManager::Pnpm, PackageManager::Pnpm6] {
            let found = mgr.get_package_jsons(&basic, &RepoFiles::new()).unwrap();
            let mut found = Vec::from_iter(found);
            found.sort();
            assert_eq!(found, basic_expected, "{}", mgr.name());
        }
    }

    #[test]
    fn workspace_discovery_is_consistent_across_javascript_package_managers() {
        let (_dir, repo_root) = temp_repo_root().unwrap();
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{"workspaces":["packages/**"]}"#,
        )
        .unwrap();
        std::fs::write(
            repo_root
                .join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - packages/**\n",
        )
        .unwrap();
        std::fs::write(
            repo_root
                .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - packages/**\n",
        )
        .unwrap();

        for (components, name) in [
            (&["packages", "app"][..], "app"),
            (&["packages", "group", "nested"][..], "@scope/nested"),
        ] {
            let directory = repo_root.join_components(components);
            std::fs::create_dir_all(directory.as_std_path()).unwrap();
            std::fs::write(
                directory.join_component("package.json").as_std_path(),
                format!(r#"{{"name":"{name}"}}"#),
            )
            .unwrap();
        }
        // A matching directory without a manifest is not a package.
        std::fs::create_dir_all(
            repo_root
                .join_components(&["packages", "missing"])
                .as_std_path(),
        )
        .unwrap();

        let package_managers = [
            PackageManager::Npm,
            PackageManager::Pnpm9,
            PackageManager::Yarn,
            PackageManager::Berry,
            PackageManager::Bun,
            PackageManager::Vlt,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Npm),
            },
            PackageManager::Aube {
                lockfile: Box::new(PackageManager::Npm),
            },
        ];

        for package_manager in package_managers {
            let mut manifests = package_manager
                .get_package_jsons(&repo_root, &RepoFiles::new())
                .unwrap()
                .map(|path| repo_root.anchor(path).unwrap().to_unix().to_string())
                .collect::<Vec<_>>();
            manifests.sort();

            assert_eq!(
                manifests,
                [
                    "packages/app/package.json",
                    "packages/group/nested/package.json",
                ],
                "{} workspace discovery",
                package_manager.name()
            );
        }
    }

    #[test]
    fn test_get_workspace_ignores() {
        let root = repo_root();
        let fixtures = root.join_components(&[
            "crates",
            "turborepo-repository",
            "src",
            "package_manager",
            "fixtures",
        ]);
        for mgr in &[
            PackageManager::Npm,
            PackageManager::Yarn,
            PackageManager::Berry,
            PackageManager::Pnpm,
            PackageManager::Pnpm6,
            PackageManager::Vlt,
        ] {
            let globs = mgr
                .get_workspace_globs(&fixtures, &RepoFiles::new())
                .unwrap();
            let ignores: HashSet<String> = HashSet::from_iter(globs.raw_exclusions);
            let expected: &[&str] = match mgr {
                PackageManager::Npm | PackageManager::Vlt => &["**/node_modules/**"],
                PackageManager::Berry => &["**/node_modules", "**/.git", "**/.yarn"],
                PackageManager::Bun => &["**/node_modules", "**/.git"],
                PackageManager::Yarn => &["apps/*/node_modules/**", "packages/*/node_modules/**"],
                PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => &[
                    "**/node_modules/**",
                    "**/bower_components/**",
                    "packages/skip",
                ],
                PackageManager::Nub { .. } | PackageManager::Aube { .. } => &["**/node_modules/**"],
            };
            let expected: HashSet<String> =
                HashSet::from_iter(expected.iter().map(|s| s.to_string()));
            assert_eq!(ignores, expected);
        }
    }

    #[test]
    fn test_parse_package_manager_string() {
        let tests = vec![
            TestCase {
                name: "errors with a tag version".to_owned(),
                package_manager: Spanned::new("npm@latest".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "errors with no version".to_owned(),
                package_manager: Spanned::new("npm".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "requires fully-qualified semver versions (one digit)".to_owned(),
                package_manager: Spanned::new("npm@1".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "requires fully-qualified semver versions (two digits)".to_owned(),
                package_manager: Spanned::new("npm@1.2".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "supports custom labels".to_owned(),
                package_manager: Spanned::new("npm@1.2.3-alpha.1".to_owned()),
                expected_manager: "npm".to_owned(),
                expected_version: "1.2.3-alpha.1".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports corepack integrity hashes".to_owned(),
                package_manager: Spanned::new(COREPACK_HASHED_YARN.to_owned()),
                expected_manager: "yarn".to_owned(),
                expected_version: COREPACK_HASHED_YARN_VERSION.to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "errors with leading characters before manager".to_owned(),
                package_manager: Spanned::new("prefix npm@1.2.3".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "errors with trailing characters after version".to_owned(),
                package_manager: Spanned::new("npm@1.2.3suffix".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "only supports specified package managers".to_owned(),
                package_manager: Spanned::new("pip@1.2.3".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "supports npm".to_owned(),
                package_manager: Spanned::new("npm@0.0.1".to_owned()),
                expected_manager: "npm".to_owned(),
                expected_version: "0.0.1".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports pnpm".to_owned(),
                package_manager: Spanned::new("pnpm@0.0.1".to_owned()),
                expected_manager: "pnpm".to_owned(),
                expected_version: "0.0.1".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports yarn".to_owned(),
                package_manager: Spanned::new("yarn@111.0.1".to_owned()),
                expected_manager: "yarn".to_owned(),
                expected_version: "111.0.1".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports bun".to_owned(),
                package_manager: Spanned::new("bun@1.0.1".to_owned()),
                expected_manager: "bun".to_owned(),
                expected_version: "1.0.1".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports vlt".to_owned(),
                package_manager: Spanned::new("vlt@1.8.0".to_owned()),
                expected_manager: "vlt".to_owned(),
                expected_version: "1.8.0".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports nub".to_owned(),
                package_manager: Spanned::new("nub@0.1.0".to_owned()),
                expected_manager: "nub".to_owned(),
                expected_version: "0.1.0".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports aube".to_owned(),
                package_manager: Spanned::new("aube@0.1.0".to_owned()),
                expected_manager: "aube".to_owned(),
                expected_version: "0.1.0".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "supports custom URL".to_owned(),
                package_manager: Spanned::new("npm@https://some-npm-fork".to_owned()),
                expected_manager: "npm".to_owned(),
                expected_version: "https://some-npm-fork".to_owned(),
                expected_error: false,
            },
            TestCase {
                name: "errors with leading whitespace before URL manager".to_owned(),
                package_manager: Spanned::new(" npm@https://some-npm-fork".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
            TestCase {
                name: "errors with trailing whitespace after URL".to_owned(),
                package_manager: Spanned::new("npm@https://some-npm-fork ".to_owned()),
                expected_manager: "".to_owned(),
                expected_version: "".to_owned(),
                expected_error: true,
            },
        ];

        for case in tests {
            let result = PackageManager::parse_package_manager_string(&case.package_manager);
            let Ok((received_manager, received_version)) = result else {
                assert!(case.expected_error, "{}: received error", case.name);
                continue;
            };

            assert_eq!(received_manager, case.expected_manager);
            assert_eq!(received_version, case.expected_version);
        }
    }

    #[test]
    fn package_manager_fast_path_preserves_legacy_parser() {
        let legacy = regex::Regex::new(
            r"\A(?P<manager>aube|bun|npm|nub|pnpm|vlt|yarn)@(?P<version>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?|https?://\S+)\z",
        )
        .unwrap();
        for name in [
            "npm", "pnpm", "yarn", "bun", "vlt", "nub", "aube", "pip", " npm", "npm ", "Npm", "",
            "npm@",
        ] {
            for version in [
                "",
                " ",
                " 1.2.3",
                "1.2.3@4.5.6",
                "1.2.3.4",
                "1.2.3",
                "0.0.0",
                "10.20.30",
                "1.2.3-alpha.1+sha512.abc",
                "01.02.03",
                "99999999999999999999999.2.3",
                "١.٢.٣",
                "1.2.3-01",
                "1.2.3-.",
                "1.2.3+..",
                "1.2.3-",
                "1.2.3+",
                "1.2",
                "latest",
                "v1.2.3",
                "1.2.3\n",
                "1.2.3suffix",
                "https://example.com/a@b",
                "http://例.example/x",
                "https://",
                "https://example.com/\u{a0}",
                "https://example.com/\n",
            ] {
                let input = Spanned::new(format!("{name}@{version}"));
                let expected = legacy.captures(&input).map(|captures| {
                    (
                        captures.name("manager").unwrap().as_str(),
                        captures.name("version").unwrap().as_str(),
                    )
                });
                let result = PackageManager::parse_package_manager_string(&input);
                match expected {
                    Some(expected) => {
                        let (name, version) = result.unwrap();
                        assert_eq!((name, version), expected, "{input:?}");
                        assert_eq!(name.as_ptr(), input.as_ptr());
                        assert_eq!(version.as_ptr(), input[name.len() + 1..].as_ptr());
                    }
                    None => {
                        let Error::InvalidPackageManager { pattern, .. } = result.unwrap_err()
                        else {
                            panic!("expected InvalidPackageManager for {input:?}");
                        };
                        assert_eq!(pattern, legacy.as_str(), "{input:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_read_package_manager() -> Result<(), Error> {
        let dir = TempDir::new()?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let mut package_json = PackageJson {
            package_manager: Some(Spanned::new("npm@8.19.4".to_string())),
            ..Default::default()
        };
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Npm);

        package_json.package_manager = Some(Spanned::new("yarn@2.0.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Berry);

        package_json.package_manager = Some(Spanned::new(COREPACK_HASHED_YARN.to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Berry);

        package_json.package_manager = Some(Spanned::new("yarn@1.9.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Yarn);

        package_json.package_manager = Some(Spanned::new("pnpm@6.0.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm6);

        package_json.package_manager = Some(Spanned::new("pnpm@7.2.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm);

        package_json.package_manager = Some(Spanned::new("pnpm@9.12.3".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm9);

        package_json.package_manager = Some(Spanned::new("pnpm@10.0.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm9);

        package_json.package_manager = Some(Spanned::new("pnpm@11.0.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm9);

        package_json.package_manager = Some(Spanned::new("pnpm@12.0.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Pnpm9);

        package_json.package_manager = Some(Spanned::new("bun@1.0.1".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Bun);

        package_json.package_manager = Some(Spanned::new("vlt@1.8.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Vlt);

        // nub has no lockfile of its own, so with none present it resolves to the
        // npm-compatible default lockfile.
        package_json.package_manager = Some(Spanned::new("nub@0.1.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(
            package_manager,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Npm)
            }
        );

        package_json.package_manager = Some(Spanned::new("aube@0.1.0".to_string()));
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(
            package_manager,
            PackageManager::Aube {
                lockfile: Box::new(PackageManager::Npm)
            }
        );

        Ok(())
    }

    #[test_case("npm", "10.5.0", PackageManager::Npm ; "npm")]
    #[test_case("bun", "1.1.0", PackageManager::Bun ; "bun")]
    #[test_case("vlt", "1.8.0", PackageManager::Vlt ; "vlt")]
    #[test_case("yarn", "1.22.22", PackageManager::Yarn ; "yarn classic")]
    #[test_case("yarn", "4.5.0", PackageManager::Berry ; "yarn berry")]
    #[test_case("pnpm", "6.35.1", PackageManager::Pnpm6 ; "pnpm6")]
    #[test_case("pnpm", "8.15.9", PackageManager::Pnpm ; "pnpm")]
    #[test_case("pnpm", "9.12.3", PackageManager::Pnpm9 ; "pnpm9")]
    #[test_case("pnpm", "10.0.0", PackageManager::Pnpm9 ; "pnpm10")]
    #[test_case("pnpm", "11.0.0", PackageManager::Pnpm9 ; "pnpm11")]
    #[test_case("pnpm", "12.0.0", PackageManager::Pnpm9 ; "pnpm12")]
    #[test_case("pnpm", "9.12.3-alpha.0", PackageManager::Pnpm ; "pnpm prerelease")]
    #[test_case("nub", "0.1.0", PackageManager::Nub { lockfile: Box::new(PackageManager::Npm) } ; "nub")]
    #[test_case("aube", "0.1.0", PackageManager::Aube { lockfile: Box::new(PackageManager::Npm) } ; "aube")]
    // `devEngines.packageManager.version` is a semver range; the variant is
    // selected from the range's minimum satisfying version.
    #[test_case("pnpm", "^9.0.0", PackageManager::Pnpm9 ; "pnpm9 caret range")]
    #[test_case("pnpm", "9", PackageManager::Pnpm9 ; "pnpm9 major-only range")]
    #[test_case("pnpm", ">=9.0.0 <10.0.0", PackageManager::Pnpm9 ; "pnpm9 comparator range")]
    #[test_case("pnpm", ">=9.0.0 <10.0.0 || >=9.5.0 <10.0.0", PackageManager::Pnpm9 ; "pnpm9 same-major or range")]
    #[test_case("pnpm", "^6.35.1", PackageManager::Pnpm6 ; "pnpm6 caret range")]
    #[test_case("yarn", "^4.0.0", PackageManager::Berry ; "yarn berry range")]
    #[test_case("yarn", "^1.22.0", PackageManager::Yarn ; "yarn classic range")]
    fn test_read_dev_engines_package_manager(
        name: &str,
        version: &str,
        expected: PackageManager,
    ) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = dev_engines_package_manager(json!(name), json!(version));

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(package_manager, expected);
        for on_fail in [
            json!("ignore"),
            json!("warn"),
            json!(null),
            json!([{"invalid": true}]),
        ] {
            let package_json = self::package_json(json!({
                "devEngines": {
                    "packageManager": {"name": name, "version": version, "onFail": on_fail}
                }
            }));
            assert_eq!(
                PackageManager::get_package_manager(&repo_root, &package_json)?,
                expected
            );
        }
        Ok(())
    }

    #[test_case("npm", PackageManager::Npm ; "npm")]
    #[test_case("bun", PackageManager::Bun ; "bun")]
    #[test_case("vlt", PackageManager::Vlt ; "vlt")]
    #[test_case("pnpm", PackageManager::Pnpm ; "pnpm URL retains lockfile detection")]
    #[test_case("yarn", PackageManager::Yarn ; "yarn URL retains lockfile detection")]
    #[test_case("nub", PackageManager::Nub { lockfile: Box::new(PackageManager::Pnpm9) } ; "nub underlying pnpm9")]
    #[test_case("aube", PackageManager::Aube { lockfile: Box::new(PackageManager::Pnpm9) } ; "aube underlying pnpm9")]
    fn test_all_family_url_declarations(name: &str, expected: PackageManager) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")?;
        if name == "yarn" {
            repo_root
                .join_component(yarn::LOCKFILE)
                .create_with_contents("# yarn lockfile v1\n")?;
        }
        let package_json = package_json(json!({
            "packageManager": format!("{name}@https://example.com/a@b")
        }));
        assert_eq!(
            PackageManager::get_package_manager(&repo_root, &package_json)?,
            expected
        );
        Ok(())
    }

    #[test]
    fn test_top_level_package_manager_takes_precedence_over_dev_engines() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = package_json(json!({
            "packageManager": "npm@10.5.0",
            "devEngines": {
                "packageManager": {
                    "name": "not-supported",
                    "version": 1
                }
            }
        }));

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(package_manager, PackageManager::Npm);
        Ok(())
    }

    #[test_case(json!({"devEngines": []}), "`devEngines` must be an object" ; "devEngines array")]
    #[test_case(json!({"devEngines": null}), "`devEngines` must be an object" ; "devEngines null")]
    #[test_case(json!({"devEngines": {"packageManager": []}}), "`devEngines.packageManager` must be an object" ; "packageManager array")]
    #[test_case(json!({"devEngines": {"packageManager": null}}), "`devEngines.packageManager` must be an object" ; "packageManager null")]
    #[test_case(json!({"devEngines": {"packageManager": {}}}), "expected" ; "empty object")]
    #[test_case(json!({"devEngines": {"packageManager": {"version": "9.12.3"}}}), "name` is required" ; "missing name")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": 1, "version": "9.12.3"}}}), "name` must be a string" ; "non-string name")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "", "version": "9.12.3"}}}), "name` must not be empty" ; "empty name")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": " pnpm", "version": "9.12.3"}}}), "name` must not contain" ; "name whitespace")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pip", "version": 1}}}), "name` must be one of" ; "unsupported name before version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm"}}}), "version` is required" ; "missing version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": 1}}}), "version` must be a string" ; "non-string version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": ""}}}), "version` must not be empty" ; "empty version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": " 9.12.3"}}}), "version` must not contain" ; "version whitespace")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": "https://registry.npmjs.org/pnpm/-/pnpm-9.12.3.tgz"}}}), "valid semantic version range" ; "url version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": "9.12.3+sha512.Purxi/Zex=="}}}), "valid semantic version range" ; "integrity version")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": "*"}}}), "one major version" ; "any range")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": ">=9.0.0"}}}), "one major version" ; "open-ended range")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": ">=6.0.0 <10.0.0"}}}), "one major version" ; "cross-major comparator range")]
    #[test_case(json!({"devEngines": {"packageManager": {"name": "pnpm", "version": "9 || 10"}}}), "one major version" ; "cross-major or range")]
    fn test_invalid_dev_engines_package_manager(
        value: serde_json::Value,
        expected_message: &str,
    ) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = package_json(value);

        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        let Error::InvalidDevEnginesPackageManager { message, .. } = err else {
            panic!("expected InvalidDevEnginesPackageManager, got {err:?}");
        };
        assert!(
            message.contains(expected_message),
            "expected {message:?} to contain {expected_message:?}"
        );
        Ok(())
    }

    #[test_case(json!([]), "`devEngines.packageManager` must be an object", "[]" ; "array")]
    #[test_case(json!({}), "expected `{ \"name\": \"pnpm\", \"version\": \"9.12.3\" }`", "\"packageManager\"" ; "empty object")]
    #[test_case(json!({"version": "9.12.3"}), "`devEngines.packageManager.name` is required", "\"packageManager\"" ; "missing name")]
    #[test_case(json!({"name": 1, "version": 2}), "`devEngines.packageManager.name` must be a string", "1" ; "name type before version")]
    #[test_case(json!({"name": "", "version": 1}), "`devEngines.packageManager.name` must not be empty", "\"\"" ; "empty name before version")]
    #[test_case(json!({"name": " pnpm", "version": 1}), "`devEngines.packageManager.name` must not contain leading or trailing whitespace", "\" pnpm\"" ; "name whitespace before version")]
    #[test_case(json!({"name": "pip", "version": 1}), "`devEngines.packageManager.name` must be one of `npm`, `pnpm`, `yarn`, `bun`, `vlt`, `nub`, or `aube`", "\"pip\"" ; "unknown name before version")]
    #[test_case(json!({"name": "pnpm", "onFail": "ignore"}), "`devEngines.packageManager.version` is required", "\"packageManager\"" ; "name-only ignores onFail")]
    #[test_case(json!({"name": "pnpm", "version": 1}), "`devEngines.packageManager.version` must be a string", "1" ; "version type")]
    #[test_case(json!({"name": "pnpm", "version": ""}), "`devEngines.packageManager.version` must not be empty", "\"\"" ; "empty version")]
    #[test_case(json!({"name": "pnpm", "version": "9.12.3 "}), "`devEngines.packageManager.version` must not contain leading or trailing whitespace", "\"9.12.3 \"" ; "version whitespace")]
    fn test_dev_engines_structural_diagnostic_parity(
        entry: serde_json::Value,
        expected_message: &str,
        expected_snippet: &str,
    ) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let contents = json!({"devEngines": {"packageManager": entry}}).to_string();
        let package_json = PackageJson::load_from_str(&contents, "package.json").unwrap();
        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
        let Error::InvalidDevEnginesPackageManager {
            message,
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InvalidDevEnginesPackageManager with span, got {err:?}");
        };
        assert_eq!(message, expected_message);
        assert_eq!(
            &contents[span.offset()..span.offset() + span.len()],
            expected_snippet
        );
        assert_eq!(text.inner(), &contents);
        Ok(())
    }

    #[test_case("" ; "empty")]
    #[test_case("npm" ; "missing separator")]
    #[test_case("npm@" ; "empty version")]
    #[test_case("npm@@1.2.3" ; "extra separator")]
    #[test_case("@1.2.3" ; "empty name")]
    #[test_case("pip@1.2.3" ; "unknown name")]
    #[test_case("npm@1.2.3\n" ; "trailing newline")]
    fn test_legacy_package_manager_error_spans(input: &str) {
        let contents = json!({"packageManager": input}).to_string();
        let package_json = PackageJson::load_from_str(&contents, "package.json").unwrap();
        let declaration = package_json.package_manager.as_ref().unwrap();
        let (expected_span, expected_text) = declaration.span_and_text("package.json");
        let err = PackageManager::parse_package_manager_string(declaration).unwrap_err();
        let Error::InvalidPackageManager { span, text, .. } = err else {
            panic!("expected InvalidPackageManager, got {err:?}");
        };
        assert_eq!(span, expected_span);
        assert_eq!(text.inner(), expected_text.inner());
    }

    #[test]
    fn test_missing_dev_engines_package_manager_version_span() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let contents = r#"{
  "devEngines": {
    "packageManager": {
      "name": "pnpm"
    }
  }
}"#;
        let package_json = PackageJson::load_from_str(contents, "package.json").unwrap();

        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        let Error::InvalidDevEnginesPackageManager {
            span: Some(span), ..
        } = err
        else {
            panic!("expected InvalidDevEnginesPackageManager with span, got {err:?}");
        };
        let snippet = &contents[span.offset()..span.offset() + span.len()];
        assert_eq!(snippet, "\"packageManager\"");
        assert!(!snippet.contains("devEngines"));
        Ok(())
    }

    #[test]
    fn test_missing_declarations_produces_missing_package_manager_error() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = package_json(json!({}));

        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        assert!(matches!(err, Error::MissingPackageManager));
        assert!(err.to_string().contains("devEngines.packageManager"));
        Ok(())
    }

    #[test]
    fn test_read_or_detect_does_not_infer_missing_declarations() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;
        let package_json = package_json(json!({}));

        let err =
            PackageManager::read_or_detect_package_manager(&package_json, &repo_root).unwrap_err();
        assert!(matches!(err, Error::MissingPackageManager));

        let err = PackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)
            .unwrap_err();
        assert!(matches!(err, Error::MissingPackageManager));
        Ok(())
    }

    #[test]
    fn package_manager_info_displays_raw_declaration_not_compatibility_name() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let cases = [
            ("pnpm@10.0.0", PackageManager::Pnpm9, "pnpm@10.0.0"),
            ("pnpm@11.0.0", PackageManager::Pnpm9, "pnpm@11.0.0"),
            ("pnpm@12.0.0", PackageManager::Pnpm9, "pnpm@12.0.0"),
            (
                "pnpm@12.0.0+sha512.abc",
                PackageManager::Pnpm9,
                "pnpm@12.0.0+sha512.abc",
            ),
            ("yarn@4.5.0", PackageManager::Berry, "yarn@4.5.0"),
        ];
        for (declaration, expected_manager, expected_display) in cases {
            let package_json = package_json(json!({"packageManager": declaration}));
            assert_eq!(
                PackageManager::get_package_manager(&repo_root, &package_json)?,
                expected_manager,
                "{declaration}"
            );
            let info =
                PackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)?;
            assert_eq!(info.to_string(), expected_display, "{declaration}");
            assert_eq!(
                PackageManager::read_or_detect_package_manager(&package_json, &repo_root)?,
                expected_manager,
                "{declaration}"
            );
        }

        let prerelease = package_json(json!({"packageManager": "pnpm@12.0.0-alpha.1"}));
        let prerelease_manager = PackageManager::get_package_manager(&repo_root, &prerelease)?;
        assert_eq!(
            PackageManager::read_or_detect_package_manager_info(&prerelease, &repo_root)?
                .to_string(),
            "pnpm@12.0.0-alpha.1"
        );
        assert_eq!(
            PackageManager::read_or_detect_package_manager(&prerelease, &repo_root)?,
            prerelease_manager
        );

        let range = dev_engines_package_manager(json!("pnpm"), json!("^12.0.0"));
        assert_eq!(
            PackageManager::get_package_manager(&repo_root, &range)?,
            PackageManager::Pnpm9
        );
        assert_eq!(
            PackageManager::read_or_detect_package_manager_info(&range, &repo_root)?.to_string(),
            "pnpm@^12.0.0"
        );
        Ok(())
    }

    #[test]
    fn package_manager_field_display_precedes_dev_engines() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = package_json(json!({
            "packageManager": "pnpm@8.15.9",
            "devEngines": {
                "packageManager": {"name": "pnpm", "version": "^12.0.0"}
            }
        }));

        assert_eq!(
            PackageManager::get_package_manager(&repo_root, &package_json)?,
            PackageManager::Pnpm
        );
        assert_eq!(
            PackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)?
                .to_string(),
            "pnpm@8.15.9"
        );
        Ok(())
    }

    #[test]
    fn url_and_rejected_declaration_display_omit_version() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")?;

        let url = package_json(json!({
            "packageManager": "pnpm@https://registry.npmjs.org/pnpm/-/pnpm-12.0.0.tgz"
        }));
        assert_eq!(
            PackageManager::read_or_detect_package_manager_info(&url, &repo_root)?.to_string(),
            "pnpm"
        );
        assert_eq!(
            PackageManager::read_or_detect_package_manager(&url, &repo_root)?,
            PackageManager::Pnpm
        );

        let rejected = package_json(json!({"packageManager": "pnpm@latest"}));
        assert!(PackageManager::get_package_manager(&repo_root, &rejected).is_err());
        let rejected_info =
            PackageManager::read_or_detect_package_manager_info(&rejected, &repo_root)?;
        assert_eq!(rejected_info.to_string(), "pnpm");
        assert_eq!(
            PackageManager::read_or_detect_package_manager(&rejected, &repo_root)?,
            PackageManager::Pnpm
        );
        Ok(())
    }

    #[test]
    fn dev_engines_invalid_range_does_not_fall_back_to_lockfile() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!(">=9.0.0"));

        let err = PackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)
            .unwrap_err();
        let Error::InvalidDevEnginesPackageManager { message, .. } = err else {
            panic!("expected InvalidDevEnginesPackageManager, got {err:?}");
        };
        assert!(
            message.contains("one major version"),
            "expected {message:?} to contain one major version"
        );
        Ok(())
    }

    #[test]
    fn test_native_nub_lockfile_does_not_affect_existing_lockfile_detection() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;

        assert_eq!(
            PackageManager::detect_package_manager(&repo_root)?,
            PackageManager::Npm
        );

        std::fs::remove_file(repo_root.join_component(npm::LOCKFILE).as_std_path())?;
        std::fs::write(
            repo_root.join_component(pnpm::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;

        assert_eq!(
            PackageManager::detect_package_manager(&repo_root)?,
            PackageManager::Pnpm
        );
        Ok(())
    }

    #[test]
    fn test_native_nub_lockfile_is_ignored_by_detection() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        // A native `nub.lock` does not participate in detection (nub is
        // field-only), so a co-present `pnpm-lock.yaml` resolves cleanly to pnpm
        // rather than producing an ambiguous multi-manager result.
        std::fs::write(
            repo_root.join_component(nub::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;
        std::fs::write(
            repo_root.join_component(pnpm::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;

        assert_eq!(
            PackageManager::detect_package_manager(&repo_root)?,
            PackageManager::Pnpm
        );
        Ok(())
    }

    #[test]
    fn test_nub_links_workspace_packages_unlike_underlying_pnpm() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        // A pnpm9 manager with no workspace config defaults link-workspace-packages
        // to false; nub links bare specifiers (`"*"`) to local workspace packages,
        // so the Nub variant must report true regardless of its pnpm9 lockfile.
        // Without this, every internal workspace edge declared without the
        // `workspace:` protocol is dropped from the graph.
        assert!(!PackageManager::Pnpm9.link_workspace_packages(&repo_root, &RepoFiles::new()));
        assert!(
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Pnpm9)
            }
            .link_workspace_packages(&repo_root, &RepoFiles::new())
        );
        Ok(())
    }

    #[test]
    fn test_native_aube_lockfile_detects_aube() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(
            repo_root.join_component(aube::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;

        assert_eq!(
            PackageManager::detect_package_manager(&repo_root)?,
            PackageManager::Aube {
                lockfile: Box::new(PackageManager::Pnpm9)
            }
        );
        Ok(())
    }

    #[test]
    fn test_dev_engines_aube_native_workspace_file() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::create_dir_all(repo_root.join_components(&["apps", "web"]).as_std_path())?;
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{
  "devEngines": {
    "packageManager": {
      "name": "aube",
      "version": "0.1.0"
    }
  }
}"#,
        )?;
        std::fs::write(
            repo_root
                .join_components(&["apps", "web", "package.json"])
                .as_std_path(),
            r#"{"name":"web"}"#,
        )?;
        std::fs::write(
            repo_root
                .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - apps/*\n",
        )?;
        std::fs::write(
            repo_root.join_component(aube::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;
        let package_json = PackageJson::load(&repo_root.join_component("package.json"))?;

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;
        let found: HashSet<AbsoluteSystemPathBuf> =
            HashSet::from_iter(package_manager.get_package_jsons(&repo_root, &RepoFiles::new())?);

        assert_eq!(
            package_manager,
            PackageManager::Aube {
                lockfile: Box::new(PackageManager::Pnpm9)
            }
        );
        assert_eq!(
            found,
            HashSet::from_iter([repo_root.join_components(&["apps", "web", "package.json"])])
        );
        assert_eq!(
            package_manager.lockfile_path(&repo_root),
            repo_root.join_component(aube::LOCKFILE)
        );
        package_manager.read_lockfile(&repo_root, &package_json, &RepoFiles::new())?;
        Ok(())
    }

    #[test]
    fn test_dev_engines_nub_matches_underlying_pnpm_lockfile() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root.join_component(pnpm::LOCKFILE).create()?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.1.0"));

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(
            package_manager,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Pnpm)
            }
        );
        Ok(())
    }

    #[test]
    fn test_dev_engines_nub_native_lockfile_uses_package_json_workspaces() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::create_dir_all(repo_root.join_components(&["apps", "web"]).as_std_path())?;
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{
  "devEngines": {
    "packageManager": {
      "name": "nub",
      "version": "0.2.10"
    }
  },
  "workspaces": ["apps/*"]
}"#,
        )?;
        std::fs::write(
            repo_root
                .join_components(&["apps", "web", "package.json"])
                .as_std_path(),
            r#"{"name":"web"}"#,
        )?;
        std::fs::write(
            repo_root.join_component(nub::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;
        let package_json = PackageJson::load(&repo_root.join_component("package.json"))?;

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;
        let found: HashSet<AbsoluteSystemPathBuf> =
            HashSet::from_iter(package_manager.get_package_jsons(&repo_root, &RepoFiles::new())?);

        assert_eq!(
            package_manager,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Pnpm9)
            }
        );
        assert_eq!(
            found,
            HashSet::from_iter([repo_root.join_components(&["apps", "web", "package.json"])])
        );
        assert_eq!(
            package_manager.lockfile_path(&repo_root),
            repo_root.join_component(nub::LOCKFILE)
        );
        package_manager.read_lockfile(&repo_root, &package_json, &RepoFiles::new())?;
        Ok(())
    }

    #[test]
    fn test_dev_engines_nub_prefers_selected_bun_lockfile_over_native_lockfile() -> Result<(), Error>
    {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root.join_component(bun::LOCKFILE).create()?;
        repo_root
            .join_component(nub::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.6.0"));

        let package_manager = PackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(
            package_manager,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Bun)
            }
        );
        assert_eq!(
            package_manager.lockfile_path(&repo_root),
            repo_root.join_component(bun::LOCKFILE)
        );
        Ok(())
    }

    #[test]
    fn test_dev_engines_package_manager_lockfile_mismatch() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!("9.12.3"));

        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        assert!(matches!(
            err,
            Error::PackageManagerLockfileMismatch { declared, detected, .. }
                if declared == "pnpm" && detected == "npm"
        ));
        Ok(())
    }

    #[test]
    fn test_dev_engines_package_manager_multiple_lockfiles() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;
        std::fs::write(repo_root.join_component(pnpm::LOCKFILE).as_std_path(), "")?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!("9.12.3"));

        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        assert!(matches!(err, Error::MultiplePackageManagers { .. }));
        Ok(())
    }

    #[test]
    fn test_vlt_lockfile_is_detected() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(vlt::LOCKFILE).as_std_path(), "{}")?;

        assert_eq!(
            PackageManager::detect_package_manager(&repo_root)?,
            PackageManager::Vlt
        );

        // a declaration has to agree with it
        let package_json = dev_engines_package_manager(json!("npm"), json!("10.5.0"));
        let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
        assert!(matches!(
            err,
            Error::PackageManagerLockfileMismatch { declared, detected, .. }
                if declared == "npm" && detected == "vlt"
        ));
        Ok(())
    }

    #[test]
    fn test_vlt_lockfile_next_to_another_lockfile() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;
        std::fs::write(repo_root.join_component(vlt::LOCKFILE).as_std_path(), "{}")?;

        // Two lockfiles do not say which package manager is in use, whether
        // the question is asked without a declaration or to check
        // `devEngines.packageManager`.
        for declared in ["npm", "vlt"] {
            let package_json = dev_engines_package_manager(json!(declared), json!("10.5.0"));
            let err = PackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
            assert!(matches!(
                err,
                Error::MultiplePackageManagers { managers } if managers == ["npm", "vlt"]
            ));
        }
        let err = PackageManager::detect_package_manager(&repo_root).unwrap_err();
        assert!(matches!(
            err,
            Error::MultiplePackageManagers { managers } if managers == ["npm", "vlt"]
        ));

        // the `packageManager` field settles it without looking at lockfiles
        let mut package_json = PackageJson::default();
        for (declared, expected) in [
            ("npm@10.5.0", PackageManager::Npm),
            ("vlt@1.9.0", PackageManager::Vlt),
        ] {
            package_json.package_manager = Some(Spanned::new(declared.to_string()));
            assert_eq!(
                PackageManager::get_package_manager(&repo_root, &package_json)?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn test_vlt_workspace_configuration() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let vlt = PackageManager::Vlt;
        let repo_files = RepoFiles::new();
        let write = |file: &str, contents: &str| {
            std::fs::write(repo_root.join_component(file).as_std_path(), contents)
        };
        assert_eq!(
            vlt.workspace_membership_paths(),
            ["vlt.json", "pnpm-workspace.yaml"]
        );

        // a single package: nothing declares workspaces
        write("package.json", "{}")?;
        assert!(matches!(
            vlt.get_workspace_globs(&repo_root, &repo_files),
            Err(Error::Workspace(_))
        ));
        assert_eq!(
            vlt.workspace_configuration_paths(&repo_root, &repo_files)?,
            ["vlt.json"]
        );

        // the fallback of the fallback is carried along while it is in use
        write("pnpm-workspace.yaml", "packages:\n  - \"packages/*\"\n")?;
        assert_eq!(
            vlt.workspace_configuration_paths(&repo_root, &repo_files)?,
            ["vlt.json", "pnpm-workspace.yaml"]
        );
        assert_eq!(
            vlt.workspace_glob_source(&repo_root, &repo_files),
            repo_root.join_component("pnpm-workspace.yaml")
        );
        write("package.json", r#"{"workspaces": ["packages/*"]}"#)?;
        assert_eq!(
            vlt.workspace_configuration_paths(&repo_root, &repo_files)?,
            ["vlt.json"]
        );
        assert_eq!(
            vlt.workspace_glob_source(&repo_root, &repo_files),
            repo_root.join_component("package.json")
        );

        // vlt refuses a vlt.json it cannot read, so there are no packages
        // to fall back to
        write("vlt.json", r#"{"workspaces": ["packages/*"],}"#)?;
        let err = vlt
            .get_workspace_globs(&repo_root, &repo_files)
            .unwrap_err();
        assert!(!matches!(err, Error::Workspace(_)), "{err}");
        assert!(err.to_string().starts_with("vlt.json: "), "{err}");
        Ok(())
    }

    #[test]
    fn test_requires_dev_workspaces_on_install() {
        for (manager, expected) in [
            (PackageManager::Bun, true),
            (PackageManager::Vlt, true),
            (
                PackageManager::Nub {
                    lockfile: Box::new(PackageManager::Bun),
                },
                true,
            ),
            (PackageManager::Npm, false),
            (PackageManager::Pnpm9, false),
            (PackageManager::Berry, false),
        ] {
            assert_eq!(
                manager.requires_dev_workspaces_on_install(),
                expected,
                "{manager:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_allow_no_package_manager_bypasses_dev_engines_validation() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}")?;
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{"workspaces":[]}"#,
        )?;
        let package_json = package_json(json!({
            "devEngines": {
                "packageManager": {
                    "name": "pnpm",
                    "version": "not-semver"
                }
            }
        }));
        let mut builder = LocalPackageDiscoveryBuilder::new(repo_root, None, Some(package_json));
        builder.with_allow_no_package_manager(true);

        let discovery = builder.build()?;
        let response = discovery.discover_packages().await.unwrap();

        assert_eq!(response.package_manager, PackageManager::Npm);
        Ok(())
    }

    #[tokio::test]
    async fn test_allow_no_package_manager_uses_valid_dev_engines_nub() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{
  "devEngines": {
    "packageManager": {
      "name": "nub",
      "version": "0.2.10"
    }
  },
  "workspaces": []
}"#,
        )?;
        std::fs::write(
            repo_root.join_component(nub::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.2.10"));
        let mut builder = LocalPackageDiscoveryBuilder::new(repo_root, None, Some(package_json));
        builder.with_allow_no_package_manager(true);

        let discovery = builder.build()?;
        let response = discovery.discover_packages().await.unwrap();

        assert_eq!(
            response.package_manager,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Pnpm9)
            }
        );
        Ok(())
    }

    #[test]
    fn test_read_yarn_url_package_manager_from_lockfile() -> Result<(), Error> {
        let dir = TempDir::new()?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let package_json = PackageJson {
            package_manager: Some(Spanned::new(
                "yarn@https://repo.yarnpkg.com/4.5.0/packages/yarnpkg-cli/bin/yarn.js".to_string(),
            )),
            ..Default::default()
        };
        let lockfile_path = repo_root.join_component(yarn::LOCKFILE);

        std::fs::write(
            lockfile_path.as_std_path(),
            "# This file is generated by running \"yarn install\" inside your \
             project.\n\n__metadata:\n  version: 6\n  cacheKey: 8\n",
        )?;
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Berry);

        std::fs::write(
            lockfile_path.as_std_path(),
            "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn lockfile \
             v1\n",
        )?;
        let package_manager = PackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, PackageManager::Yarn);

        Ok(())
    }

    #[test]
    fn test_read_yarn_url_package_manager_errors_on_unrecognized_lockfile() -> Result<(), Error> {
        let dir = TempDir::new()?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let package_json = PackageJson {
            package_manager: Some(Spanned::new("yarn@https://example.com/yarn.js".to_string())),
            ..Default::default()
        };
        let lockfile_path = repo_root.join_component(yarn::LOCKFILE);
        std::fs::write(lockfile_path.as_std_path(), "not a yarn lockfile\n")?;

        let err = PackageManager::get_package_manager(repo_root, &package_json).unwrap_err();
        assert!(matches!(err, Error::UnrecognizedYarnLockfile(_)));

        Ok(())
    }

    #[test]
    fn test_globs_test() {
        struct TestCase {
            globs: WorkspaceGlobs,
            root: AbsoluteSystemPathBuf,
            target: AbsoluteSystemPathBuf,
            output: Result<bool, Error>,
        }

        #[cfg(unix)]
        let root = AbsoluteSystemPathBuf::new("/a/b/c").unwrap();
        #[cfg(windows)]
        let root = AbsoluteSystemPathBuf::new("C:\\a\\b\\c").unwrap();

        #[cfg(unix)]
        let target = AbsoluteSystemPathBuf::new("/a/b/c/d/e/f").unwrap();
        #[cfg(windows)]
        let target = AbsoluteSystemPathBuf::new("C:\\a\\b\\c\\d\\e\\f").unwrap();

        let tests = [TestCase {
            globs: WorkspaceGlobs::new(vec!["d/**".to_string()], vec![]).unwrap(),
            root,
            target,
            output: Ok(true),
        }];

        for test in tests {
            match test.globs.target_is_workspace(&test.root, &test.target) {
                Ok(value) => assert_eq!(value, test.output.unwrap()),
                Err(value) => assert_eq!(value.to_string(), test.output.unwrap_err().to_string()),
            };
        }
    }

    #[test]
    fn test_nested_workspace_globs() -> Result<(), Error> {
        let top_level: PackageJsonWorkspaces =
            serde_json::from_str("{ \"workspaces\": [\"packages/**\"]}")?;
        assert_eq!(top_level.workspaces.as_ref(), vec!["packages/**"]);
        let nested: PackageJsonWorkspaces =
            serde_json::from_str("{ \"workspaces\": {\"packages\": [\"packages/**\"]}}")?;
        assert_eq!(nested.workspaces.as_ref(), vec!["packages/**"]);
        Ok(())
    }

    /// Test that workspace globs with leading "./" are normalized
    /// See https://github.com/vercel/turborepo/issues/8599
    #[test]
    fn test_workspace_globs_leading_dot_slash_normalized() -> Result<(), Error> {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        let package_json_path = repo_root.join_component("package.json");

        // Test with leading "./" in workspace globs
        std::fs::write(
            package_json_path.as_std_path(),
            r#"{"workspaces": ["./packages/*", "!./packages/excluded"]}"#,
        )?;

        let pm = PackageManager::Npm;
        let globs = pm.get_workspace_globs(repo_root, &RepoFiles::new())?;

        // Verify the leading "./" is stripped from inclusions
        assert_eq!(globs.raw_inclusions, vec!["packages/*"]);
        // Exclusions include both the configured exclusion (normalized) and default
        // exclusions
        assert!(
            globs
                .raw_exclusions
                .contains(&"packages/excluded".to_string())
        );
        // Make sure it's normalized (doesn't have leading "./")
        assert!(
            !globs
                .raw_exclusions
                .contains(&"./packages/excluded".to_string())
        );

        Ok(())
    }

    #[test_case(PackageManager::Npm)]
    #[test_case(PackageManager::Yarn)]
    #[test_case(PackageManager::Bun)]
    #[test_case(PackageManager::Vlt)]
    fn test_link_workspace_packages_enabled_by_default(pm: PackageManager) {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        let actual = pm.link_workspace_packages(repo_root, &RepoFiles::new());
        assert!(
            actual,
            "all package managers without a special implementation should use workspace packages"
        );
    }

    #[test]
    fn test_aube_link_workspace_packages_reads_aube_workspace_yaml() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents("packages:\n  - packages/*\nlinkWorkspacePackages: true\n")
            .unwrap();

        let package_manager = PackageManager::Aube {
            lockfile: Box::new(PackageManager::Pnpm9),
        };

        assert!(package_manager.link_workspace_packages(repo_root, &RepoFiles::new()));
    }
}
