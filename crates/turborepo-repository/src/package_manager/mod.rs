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
    ops::Range,
    sync::LazyLock,
};

use bun::BunDetector;
use itertools::{Either, Itertools};
pub use javascript::{JsPackageManager, LockfileFormat, WorkspaceSource};
use miette::{Diagnostic, NamedSource, SourceSpan};
use node_semver::{SemverError, Version};
use npm::NpmDetector;
use regex::Regex;
use serde::Serialize;
use thiserror::Error;
use ts_rs::TS;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, RelativeUnixPath};
use turborepo_lockfiles::Lockfile;
pub use turborepo_package_manager::Family;
use turborepo_package_manager::{EntryError, Spec, parse_entry, parse_spec};
use turborepo_spanned::Spanned;

use crate::{
    discovery,
    package_json::{self, PackageJson},
    package_manager::{pnpm::PnpmDetector, vlt::VltDetector, yarn::YarnDetector},
    repo_files::RepoFiles,
    workspaces::WorkspaceGlobs,
};

/// How a workspace resolves a package manager when its `package.json`
/// declaration is missing or cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManagerFallback {
    /// Use the declaration only; an unusable declaration is an error.
    DeclarationOnly,
    /// A malformed legacy `packageManager` declaration falls back to lockfile
    /// detection. A missing declaration stays an error.
    InvalidDeclaration,
    /// Any declaration error falls back to lockfile detection; a detection
    /// error surfaces.
    Detect,
    /// Any declaration error falls back to lockfile detection. When detection
    /// also fails, keep the declaration error, except for a declaration whose
    /// own fallback already failed and surfaced its detection error.
    DetectKeepingDeclaration,
    /// Any declaration error falls back to lockfile detection, then to npm.
    DetectOrNpm,
}

/// The resolved variant of a JavaScript package manager, combining its family
/// with the lockfile format it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "../../../packages/turbo-utils/src/generated/repo-description.ts")]
pub enum PackageManagerVariant {
    Npm,
    Pnpm,
    Pnpm6,
    Pnpm9,
    Yarn,
    Berry,
    Bun,
    Vlt,
    Nub,
    Aube,
}

impl PackageManagerVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Pnpm6 => "pnpm6",
            Self::Pnpm9 => "pnpm9",
            Self::Yarn => "yarn",
            Self::Berry => "berry",
            Self::Bun => "bun",
            Self::Vlt => "vlt",
            Self::Nub => "nub",
            Self::Aube => "aube",
        }
    }
}

/// The command that runs a package from the registry.
///
/// `args` are the arguments placed before the package specifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[ts(export_to = "../../../packages/turbo-utils/src/generated/repo-description.ts")]
pub struct RegistryCommand {
    /// The package manager binary or wrapper executable to run.
    pub executable: &'static str,
    /// Arguments placed before the package specifier.
    pub args: &'static [&'static str],
}

impl RegistryCommand {
    /// The arguments for running `package`, including the package specifier.
    pub fn args_for(&self, package: &str) -> Vec<String> {
        self.args
            .iter()
            .copied()
            .chain(std::iter::once(package))
            .map(str::to_owned)
            .collect()
    }

    /// A shell-style command line for running `package`.
    pub fn command_line(&self, package: &str) -> String {
        std::iter::once(self.executable)
            .chain(self.args.iter().copied())
            .chain(std::iter::once(package))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug)]
pub struct MissingWorkspaceError {
    package_manager: JsPackageManager,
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
        let err = match self.package_manager.family() {
            Family::Pnpm => {
                "pnpm-workspace.yaml: no packages found. Turborepo requires pnpm workspaces and \
                 thus packages to be defined in the root pnpm-workspace.yaml"
            }
            Family::Yarn => {
                "package.json: no workspaces found. Turborepo requires yarn workspaces to be \
                 defined in the root package.json"
            }
            Family::Npm => {
                "package.json: no workspaces found. Turborepo requires npm workspaces to be \
                 defined in the root package.json"
            }
            Family::Bun => {
                "package.json: no workspaces found. Turborepo requires bun workspaces to be \
                 defined in the root package.json"
            }
            Family::Vlt => {
                "vlt.json, package.json or pnpm-workspace.yaml: no workspaces found. Turborepo \
                 requires vlt workspaces to be defined in the root vlt.json, package.json or \
                 pnpm-workspace.yaml"
            }
            Family::Nub => {
                "package.json: no workspaces found. Turborepo requires workspaces to be defined in \
                 the root package.json"
            }
            Family::Aube => {
                "aube-workspace.yaml or package.json: no packages found. Turborepo requires \
                 workspaces to be defined in the root aube-workspace.yaml or package.json"
            }
        };
        write!(f, "{err}")
    }
}

impl From<JsPackageManager> for MissingWorkspaceError {
    fn from(value: JsPackageManager) -> Self {
        Self {
            package_manager: value,
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("I/O error: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Workspace(#[from] MissingWorkspaceError),
    #[error("YAML parsing error: {0}")]
    ParsingYaml(#[from] serde_yaml_ng::Error),
    #[error("JSON parsing error: {0}")]
    ParsingJson(#[from] serde_json::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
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
    manager: JsPackageManager,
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

impl<'a> PackageManagerInfo<'a> {
    pub(crate) fn into_manager_and_version(self) -> (JsPackageManager, Option<&'a str>) {
        (self.manager, self.declared_version)
    }
}

impl JsPackageManager {
    /// Whether this package manager uses a pnpm-family lockfile.
    pub fn is_pnpm_family(&self) -> bool {
        self.lockfile_format().is_pnpm()
    }

    /// Re-resolves the underlying lockfile format for wrapper managers from
    /// disk. No-op for other managers. Call after daemon proto round-trips that
    /// cannot carry the underlying lockfile type.
    pub fn with_resolved_nub_lockfile(self, repo_root: &AbsoluteSystemPath) -> Self {
        match self.family() {
            Family::Aube => Self::aube(aube::underlying_lockfile_manager(repo_root)),
            Family::Nub => Self::nub(nub::underlying_lockfile_manager(repo_root)),
            _ => self,
        }
    }

    pub fn supported_managers() -> &'static [Self] {
        const SUPPORTED: [JsPackageManager; 8] = [
            JsPackageManager::npm(),
            JsPackageManager::pnpm9(),
            JsPackageManager::pnpm(),
            JsPackageManager::pnpm6(),
            JsPackageManager::yarn(),
            JsPackageManager::berry(),
            JsPackageManager::bun(),
            JsPackageManager::vlt(),
        ];
        &SUPPORTED
    }

    /// The resolved manager variant, combining its family and lockfile format.
    pub fn variant(&self) -> PackageManagerVariant {
        match (self.family(), self.lockfile_format()) {
            (Family::Npm, _) => PackageManagerVariant::Npm,
            (Family::Pnpm, LockfileFormat::Pnpm(pnpm::PnpmVersion::Pnpm6)) => {
                PackageManagerVariant::Pnpm6
            }
            (Family::Pnpm, LockfileFormat::Pnpm(pnpm::PnpmVersion::Pnpm9)) => {
                PackageManagerVariant::Pnpm9
            }
            (Family::Pnpm, _) => PackageManagerVariant::Pnpm,
            (Family::Yarn, LockfileFormat::Berry) => PackageManagerVariant::Berry,
            (Family::Yarn, _) => PackageManagerVariant::Yarn,
            (Family::Bun, _) => PackageManagerVariant::Bun,
            (Family::Vlt, _) => PackageManagerVariant::Vlt,
            (Family::Nub, _) => PackageManagerVariant::Nub,
            (Family::Aube, _) => PackageManagerVariant::Aube,
        }
    }

    pub fn name(&self) -> &'static str {
        self.variant().as_str()
    }

    pub fn command(&self) -> &'static str {
        self.family().name()
    }

    /// The command that runs a package from the registry.
    pub fn registry_command(&self) -> RegistryCommand {
        match (self.family(), self.lockfile_format()) {
            (Family::Npm, _) => RegistryCommand {
                executable: "npx",
                args: &["--yes"],
            },
            (Family::Pnpm, _) => RegistryCommand {
                executable: "pnpm",
                args: &["dlx"],
            },
            (Family::Yarn, LockfileFormat::Berry) => RegistryCommand {
                executable: "yarn",
                args: &["dlx"],
            },
            // Yarn Classic has no dlx command, so retain the npx fallback.
            (Family::Yarn, _) => RegistryCommand {
                executable: "npx",
                args: &["--yes"],
            },
            (Family::Bun, _) => RegistryCommand {
                executable: "bun",
                args: &["x"],
            },
            // vlx reads flags as its own until a `--`
            (Family::Vlt, _) => RegistryCommand {
                executable: "vlx",
                args: &["--yes", "--"],
            },
            (Family::Nub, _) => RegistryCommand {
                executable: "nubx",
                args: &[],
            },
            (Family::Aube, _) => RegistryCommand {
                executable: "aubx",
                args: &[],
            },
        }
    }

    /// Returns the set of globs for the workspace.
    pub fn get_workspace_globs(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<WorkspaceGlobs, Error> {
        let globs = self.workspace_source().read(root_path, repo_files);
        self.workspace_globs_from_configured(globs.globs)
    }

    /// Compiles the configured workspace globs for this package manager,
    /// including its default exclusions.
    pub(crate) fn workspace_globs_from_configured(
        &self,
        configured: Result<Option<Vec<String>>, Error>,
    ) -> Result<WorkspaceGlobs, Error> {
        let globs =
            configured?.ok_or_else(|| Error::Workspace(MissingWorkspaceError::from(*self)))?;
        // Normalize globs by stripping leading "./" since paths are relative to the
        // root anyway and other parts of the codebase don't include the "./"
        // prefix. See https://github.com/vercel/turborepo/issues/8599
        let (inclusions, mut exclusions): (Vec<String>, Vec<String>) =
            globs.into_iter().partition_map(|glob| {
                if let Some(exclusion) = glob.strip_prefix('!') {
                    let exclusion = exclusion.strip_prefix("./").unwrap_or(exclusion);
                    Either::Right(exclusion.to_string())
                } else {
                    let glob = glob.strip_prefix("./").unwrap_or(&glob);
                    Either::Left(glob.to_string())
                }
            });
        exclusions.extend(self.get_default_exclusions());

        // Yarn appends node_modules to every other glob specified
        if self.family() == Family::Yarn && self.lockfile_format() == LockfileFormat::Yarn {
            inclusions
                .iter()
                .for_each(|inclusion| exclusions.push(format!("{inclusion}/node_modules/**")));
        }

        let globs = WorkspaceGlobs::new(inclusions, exclusions)?;
        Ok(globs)
    }

    pub fn get_default_exclusions(&self) -> impl Iterator<Item = String> {
        let ignores = match (self.family(), self.lockfile_format()) {
            (Family::Pnpm, _) => pnpm::get_default_exclusions(),
            (Family::Bun, _) => ["**/node_modules", "**/.git"].as_slice(),
            (Family::Yarn, LockfileFormat::Berry) => {
                ["**/node_modules", "**/.git", "**/.yarn"].as_slice()
            }
            // Yarn classic does its own handling above
            (Family::Yarn, _) => [].as_slice(),
            (Family::Npm | Family::Vlt | Family::Nub | Family::Aube, _) => {
                ["**/node_modules/**"].as_slice()
            }
        };
        ignores.iter().map(|s| s.to_string())
    }

    pub fn workspace_glob_source(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> AbsoluteSystemPathBuf {
        root_path.join_component(self.workspace_source().read_path(root_path, repo_files))
    }

    /// The files of `workspace_membership_paths` that this repository's
    /// install reads, for a copy of the repository to carry along.
    pub fn workspace_configuration_paths(
        &self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<Vec<&'static str>, Error> {
        Ok(self
            .workspace_source()
            .configuration_paths(root_path, repo_files))
    }

    /// Every file besides the package manifests that can change which
    /// packages the repository has.
    pub fn workspace_membership_paths(&self) -> Vec<&'static str> {
        self.workspace_source().membership_paths()
    }

    /// Whether an install needs every workspace a `devDependencies` entry
    /// names to be part of the project. A frozen install with bun or vlt
    /// fails on a manifest that names a workspace that is not there, and vlt
    /// has no install mode that skips `devDependencies` at all, so a copy of
    /// the repository without those workspaces must not name them.
    pub fn requires_dev_workspaces_on_install(&self) -> bool {
        self.lockfile_format().requires_dev_workspaces_on_install()
    }

    /// Resolve the package manager from the declaration, falling back
    /// according to `fallback`. This is the one policy owner for declaration
    /// fallback; `JavaScriptWorkspace::resolve` and the legacy detection
    /// helpers both call it.
    pub(crate) fn resolve_package_manager<'a>(
        repo_root: &AbsoluteSystemPath,
        package_json: &'a PackageJson,
        fallback: PackageManagerFallback,
    ) -> Result<PackageManagerInfo<'a>, Error> {
        let error = match Self::read_package_manager(repo_root, package_json) {
            Ok(info) => return Ok(info),
            Err(error) => error,
        };
        let narrow = matches!(
            error,
            Error::NoPackageManager(_)
                | Error::InvalidPackageManager { .. }
                | Error::InvalidVersion { .. }
        );
        let detect = match fallback {
            PackageManagerFallback::DeclarationOnly => false,
            PackageManagerFallback::InvalidDeclaration => narrow,
            PackageManagerFallback::Detect
            | PackageManagerFallback::DetectKeepingDeclaration
            | PackageManagerFallback::DetectOrNpm => true,
        };
        if !detect {
            return Err(error);
        }
        match Self::detect_package_manager(repo_root) {
            Ok(manager) => Ok(PackageManagerInfo {
                manager,
                declared_version: None,
            }),
            Err(detected_error) => match fallback {
                PackageManagerFallback::Detect | PackageManagerFallback::InvalidDeclaration => {
                    Err(detected_error)
                }
                PackageManagerFallback::DetectOrNpm => Ok(PackageManagerInfo {
                    manager: JsPackageManager::npm(),
                    declared_version: None,
                }),
                PackageManagerFallback::DetectKeepingDeclaration => {
                    if narrow {
                        Err(detected_error)
                    } else {
                        Err(error)
                    }
                }
                PackageManagerFallback::DeclarationOnly => {
                    unreachable!("declaration only does not detect")
                }
            },
        }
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

    pub(crate) fn read_package_manager<'a>(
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
                Family::Aube => {
                    JsPackageManager::aube(aube::underlying_lockfile_manager(repo_root))
                }
                Family::Npm => JsPackageManager::npm(),
                Family::Bun => JsPackageManager::bun(),
                Family::Vlt => JsPackageManager::vlt(),
                Family::Nub => JsPackageManager::nub(nub::underlying_lockfile_manager(repo_root)),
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
            Family::Aube => Ok(JsPackageManager::aube(aube::underlying_lockfile_manager(
                repo_root,
            ))),
            Family::Npm => Ok(JsPackageManager::npm()),
            Family::Bun => Ok(JsPackageManager::bun()),
            Family::Vlt => Ok(JsPackageManager::vlt()),
            Family::Nub => Ok(JsPackageManager::nub(nub::underlying_lockfile_manager(
                repo_root,
            ))),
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
        left.lockfile_format().same_family(right.lockfile_format())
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
        let native_aube = repo_root
            .join_component(aube::LOCKFILE)
            .exists()
            .then(|| JsPackageManager::aube(aube::underlying_lockfile_manager(repo_root)));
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
            [package_manager] => Ok(*package_manager),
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
        Self::resolve_package_manager(
            repo_root,
            package_json,
            PackageManagerFallback::InvalidDeclaration,
        )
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
        self.lockfile_format().lockfile_name()
    }

    pub fn workspace_configuration_path(&self) -> Option<&'static str> {
        self.workspace_source().configuration_path()
    }

    pub fn parse_lockfile(
        &self,
        root_package_json: &PackageJson,
        contents: &[u8],
        yarnrc: Option<yarnrc::YarnRc>,
    ) -> Result<Box<dyn Lockfile>, Error> {
        self.lockfile_format()
            .parse_lockfile(root_package_json, contents, yarnrc)
    }

    pub fn prune_patched_packages<R: AsRef<RelativeUnixPath>>(
        &self,
        package_json: &PackageJson,
        patches: &[R],
        repo_root: &AbsoluteSystemPath,
    ) -> PackageJson {
        self.lockfile_format()
            .prune_patched_packages(package_json, patches, repo_root)
    }

    pub fn arg_separator(&self, user_args: &[impl AsRef<str>]) -> Option<&str> {
        match (self.family(), self.lockfile_format()) {
            (Family::Yarn, LockfileFormat::Berry) => None,
            (Family::Yarn, _) | (Family::Bun, _) => {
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
            (Family::Npm | Family::Vlt, _) => Some("--"),
            (Family::Pnpm, LockfileFormat::Pnpm(pnpm::PnpmVersion::Pnpm6)) => Some("--"),
            // nub has a pnpm-compatible CLI, which forwards script arguments
            // without needing a `--` separator.
            (Family::Pnpm | Family::Nub | Family::Aube, _) => None,
        }
    }

    /// Returns whether or not the package manager will select a package in the
    /// workspace as a dependency if the `workspace:` protocol isn't used.
    /// For example if a package in the workspace has `"lib": "1.2.3"` and
    /// there's a package in the workspace with the name of `lib` and
    /// version `1.2.3` if this is true, then the local `lib` package will
    /// be used where `false` would use a `lib` package from the registry.
    pub fn link_workspace_packages(
        &self,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> bool {
        match self.family() {
            // nub links a local workspace package for a bare version specifier
            // (e.g. `"@repo/ui": "*"`), like npm/yarn/bun and unlike pnpm. It
            // does not require the `workspace:` protocol. Delegating to the
            // underlying lockfile format (pnpm) would default this to false and
            // drop every internal workspace edge declared without `workspace:`,
            // so resolve it from nub's own behavior instead.
            Family::Nub => true,
            Family::Aube => match self.lockfile_format() {
                LockfileFormat::Pnpm(pnpm_version)
                    if repo_root
                        .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                        .exists() =>
                {
                    pnpm::link_workspace_packages_from_path(
                        pnpm_version,
                        repo_root,
                        aube::WORKSPACE_CONFIGURATION_PATH,
                        repo_files,
                    )
                }
                format => Self::link_workspace_packages_for_lockfile(format, repo_root, repo_files),
            },
            Family::Pnpm => Self::link_workspace_packages_for_lockfile(
                self.lockfile_format(),
                repo_root,
                repo_files,
            ),
            // vlt links a workspace named by a plain range its version satisfies.
            Family::Yarn => match self.lockfile_format() {
                LockfileFormat::Berry => berry::link_workspace_packages(repo_root),
                _ => true,
            },
            Family::Bun | Family::Npm | Family::Vlt => true,
        }
    }

    fn link_workspace_packages_for_lockfile(
        format: LockfileFormat,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> bool {
        match format {
            LockfileFormat::Berry => berry::link_workspace_packages(repo_root),
            LockfileFormat::Pnpm(pnpm_version) => {
                pnpm::link_workspace_packages(pnpm_version, repo_root, repo_files)
            }
            LockfileFormat::Npm
            | LockfileFormat::Yarn
            | LockfileFormat::Bun
            | LockfileFormat::Vlt => true,
        }
    }

    /// Read catalog definitions from the package manager's configuration:
    /// pnpm-workspace.yaml for pnpm, vlt.json for vlt.
    pub fn read_catalogs(
        &self,
        repo_root: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Option<pnpm::PnpmCatalogs> {
        match self.lockfile_format() {
            LockfileFormat::Vlt => vlt::read_catalogs(repo_root),
            LockfileFormat::Pnpm(_) => {
                if self.family() == Family::Aube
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

    /// Whether pnpm links workspace packages, using the settings a resolution
    /// already read from `pnpm-workspace.yaml`.
    pub(crate) fn link_workspace_packages_resolved(
        &self,
        repo_root: &AbsoluteSystemPath,
        pnpm_file: Option<&pnpm::PnpmWorkspaceFile>,
    ) -> bool {
        match self.family() {
            Family::Nub => true,
            Family::Aube => match self.lockfile_format() {
                LockfileFormat::Pnpm(pnpm_version) => {
                    if repo_root
                        .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                    {
                        let aube_file = pnpm_file
                            .filter(|file| file.path() == aube::WORKSPACE_CONFIGURATION_PATH);
                        pnpm::link_workspace_packages_resolved(pnpm_version, repo_root, aube_file)
                    } else {
                        let pnpm_workspace = pnpm_file
                            .filter(|file| file.path() == pnpm::WORKSPACE_CONFIGURATION_PATH);
                        pnpm::link_workspace_packages_resolved(
                            pnpm_version,
                            repo_root,
                            pnpm_workspace,
                        )
                    }
                }
                format => Self::link_workspace_packages_resolved_for_lockfile(
                    format, repo_root, pnpm_file,
                ),
            },
            Family::Pnpm => match self.lockfile_format() {
                LockfileFormat::Pnpm(pnpm_version) => {
                    pnpm::link_workspace_packages_resolved(pnpm_version, repo_root, pnpm_file)
                }
                format => Self::link_workspace_packages_resolved_for_lockfile(
                    format, repo_root, pnpm_file,
                ),
            },
            Family::Yarn => match self.lockfile_format() {
                LockfileFormat::Berry => berry::link_workspace_packages(repo_root),
                _ => true,
            },
            Family::Bun | Family::Npm | Family::Vlt => true,
        }
    }

    fn link_workspace_packages_resolved_for_lockfile(
        format: LockfileFormat,
        repo_root: &AbsoluteSystemPath,
        pnpm_file: Option<&pnpm::PnpmWorkspaceFile>,
    ) -> bool {
        match format {
            LockfileFormat::Berry => berry::link_workspace_packages(repo_root),
            LockfileFormat::Pnpm(pnpm_version) => {
                pnpm::link_workspace_packages_resolved(pnpm_version, repo_root, pnpm_file)
            }
            LockfileFormat::Npm
            | LockfileFormat::Yarn
            | LockfileFormat::Bun
            | LockfileFormat::Vlt => true,
        }
    }

    /// Catalog definitions from the settings a resolution already read.
    pub(crate) fn read_catalogs_resolved(
        &self,
        repo_root: &AbsoluteSystemPath,
        pnpm_file: Option<&pnpm::PnpmWorkspaceFile>,
    ) -> Option<pnpm::PnpmCatalogs> {
        match self.lockfile_format() {
            LockfileFormat::Vlt => vlt::read_catalogs(repo_root),
            LockfileFormat::Pnpm(_) => {
                if self.family() == Family::Aube
                    && repo_root
                        .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                        .exists()
                {
                    pnpm_file
                        .filter(|file| file.path() == aube::WORKSPACE_CONFIGURATION_PATH)
                        .and_then(pnpm::PnpmWorkspaceFile::catalogs)
                } else {
                    pnpm_file
                        .filter(|file| file.path() == pnpm::WORKSPACE_CONFIGURATION_PATH)
                        .and_then(pnpm::PnpmWorkspaceFile::catalogs)
                }
            }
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
        let dir = TempDir::new().map_err(|source| crate::package_manager::Error::Io {
            operation: "temp_repo_root",
            source,
        })?;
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
            JsPackageManager::berry(),
            JsPackageManager::yarn(),
            JsPackageManager::npm(),
            JsPackageManager::bun(),
            JsPackageManager::vlt(),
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
        for mgr in &[JsPackageManager::pnpm(), JsPackageManager::pnpm6()] {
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
            JsPackageManager::npm(),
            JsPackageManager::pnpm9(),
            JsPackageManager::yarn(),
            JsPackageManager::berry(),
            JsPackageManager::bun(),
            JsPackageManager::vlt(),
            JsPackageManager::nub(JsPackageManager::npm().lockfile_format()),
            JsPackageManager::aube(JsPackageManager::npm().lockfile_format()),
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
            JsPackageManager::npm(),
            JsPackageManager::yarn(),
            JsPackageManager::berry(),
            JsPackageManager::pnpm(),
            JsPackageManager::pnpm6(),
            JsPackageManager::vlt(),
        ] {
            let globs = mgr
                .get_workspace_globs(&fixtures, &RepoFiles::new())
                .unwrap();
            let ignores: HashSet<String> = HashSet::from_iter(globs.raw_exclusions);
            let expected: &[&str] = match (mgr.family(), mgr.lockfile_format()) {
                (Family::Npm | Family::Vlt | Family::Nub | Family::Aube, _) => {
                    &["**/node_modules/**"]
                }
                (Family::Yarn, LockfileFormat::Berry) => {
                    &["**/node_modules", "**/.git", "**/.yarn"]
                }
                (Family::Bun, _) => &["**/node_modules", "**/.git"],
                (Family::Yarn, _) => &["apps/*/node_modules/**", "packages/*/node_modules/**"],
                (Family::Pnpm, _) => &[
                    "**/node_modules/**",
                    "**/bower_components/**",
                    "packages/skip",
                ],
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
            let result = JsPackageManager::parse_package_manager_string(&case.package_manager);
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
                let result = JsPackageManager::parse_package_manager_string(&input);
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
        let dir = TempDir::new().map_err(|source| crate::package_manager::Error::Io {
            operation: "test_read_package_manager",
            source,
        })?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let mut package_json = PackageJson {
            package_manager: Some(Spanned::new("npm@8.19.4".to_string())),
            ..Default::default()
        };
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::npm());

        package_json.package_manager = Some(Spanned::new("yarn@2.0.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::berry());

        package_json.package_manager = Some(Spanned::new(COREPACK_HASHED_YARN.to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::berry());

        package_json.package_manager = Some(Spanned::new("yarn@1.9.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::yarn());

        package_json.package_manager = Some(Spanned::new("pnpm@6.0.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm6());

        package_json.package_manager = Some(Spanned::new("pnpm@7.2.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm());

        package_json.package_manager = Some(Spanned::new("pnpm@9.12.3".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm9());

        package_json.package_manager = Some(Spanned::new("pnpm@10.0.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm9());

        package_json.package_manager = Some(Spanned::new("pnpm@11.0.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm9());

        package_json.package_manager = Some(Spanned::new("pnpm@12.0.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::pnpm9());

        package_json.package_manager = Some(Spanned::new("bun@1.0.1".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::bun());

        package_json.package_manager = Some(Spanned::new("vlt@1.8.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::vlt());

        // nub has no lockfile of its own, so with none present it resolves to the
        // npm-compatible default lockfile.
        package_json.package_manager = Some(Spanned::new("nub@0.1.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(
            package_manager,
            JsPackageManager::nub(JsPackageManager::npm().lockfile_format())
        );

        package_json.package_manager = Some(Spanned::new("aube@0.1.0".to_string()));
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(
            package_manager,
            JsPackageManager::aube(JsPackageManager::npm().lockfile_format())
        );

        Ok(())
    }

    #[test_case("npm", "10.5.0", JsPackageManager::npm() ; "npm")]
    #[test_case("bun", "1.1.0", JsPackageManager::bun() ; "bun")]
    #[test_case("vlt", "1.8.0", JsPackageManager::vlt() ; "vlt")]
    #[test_case("yarn", "1.22.22", JsPackageManager::yarn() ; "yarn classic")]
    #[test_case("yarn", "4.5.0", JsPackageManager::berry() ; "yarn berry")]
    #[test_case("pnpm", "6.35.1", JsPackageManager::pnpm6() ; "pnpm6")]
    #[test_case("pnpm", "8.15.9", JsPackageManager::pnpm() ; "pnpm")]
    #[test_case("pnpm", "9.12.3", JsPackageManager::pnpm9() ; "pnpm9")]
    #[test_case("pnpm", "10.0.0", JsPackageManager::pnpm9() ; "pnpm10")]
    #[test_case("pnpm", "11.0.0", JsPackageManager::pnpm9() ; "pnpm11")]
    #[test_case("pnpm", "12.0.0", JsPackageManager::pnpm9() ; "pnpm12")]
    #[test_case("pnpm", "9.12.3-alpha.0", JsPackageManager::pnpm() ; "pnpm prerelease")]
    #[test_case("nub", "0.1.0", JsPackageManager::nub(JsPackageManager::npm().lockfile_format()) ; "nub")]
    #[test_case("aube", "0.1.0", JsPackageManager::aube(JsPackageManager::npm().lockfile_format()) ; "aube")]
    // `devEngines.packageManager.version` is a semver range; the variant is
    // selected from the range's minimum satisfying version.
    #[test_case("pnpm", "^9.0.0", JsPackageManager::pnpm9() ; "pnpm9 caret range")]
    #[test_case("pnpm", "9", JsPackageManager::pnpm9() ; "pnpm9 major-only range")]
    #[test_case("pnpm", ">=9.0.0 <10.0.0", JsPackageManager::pnpm9() ; "pnpm9 comparator range")]
    #[test_case("pnpm", ">=9.0.0 <10.0.0 || >=9.5.0 <10.0.0", JsPackageManager::pnpm9() ; "pnpm9 same-major or range")]
    #[test_case("pnpm", "^6.35.1", JsPackageManager::pnpm6() ; "pnpm6 caret range")]
    #[test_case("yarn", "^4.0.0", JsPackageManager::berry() ; "yarn berry range")]
    #[test_case("yarn", "^1.22.0", JsPackageManager::yarn() ; "yarn classic range")]
    fn test_read_dev_engines_package_manager(
        name: &str,
        version: &str,
        expected: JsPackageManager,
    ) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let package_json = dev_engines_package_manager(json!(name), json!(version));

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;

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
                JsPackageManager::get_package_manager(&repo_root, &package_json)?,
                expected
            );
        }
        Ok(())
    }

    #[test_case("npm", JsPackageManager::npm() ; "npm")]
    #[test_case("bun", JsPackageManager::bun() ; "bun")]
    #[test_case("vlt", JsPackageManager::vlt() ; "vlt")]
    #[test_case("pnpm", JsPackageManager::pnpm() ; "pnpm URL retains lockfile detection")]
    #[test_case("yarn", JsPackageManager::yarn() ; "yarn URL retains lockfile detection")]
    #[test_case("nub", JsPackageManager::nub(JsPackageManager::pnpm9().lockfile_format()) ; "nub underlying pnpm9")]
    #[test_case("aube", JsPackageManager::aube(JsPackageManager::pnpm9().lockfile_format()) ; "aube underlying pnpm9")]
    fn test_all_family_url_declarations(
        name: &str,
        expected: JsPackageManager,
    ) -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "test_all_family_url_declarations",
                source,
            })?;
        if name == "yarn" {
            repo_root
                .join_component(yarn::LOCKFILE)
                .create_with_contents("# yarn lockfile v1\n")
                .map_err(|source| crate::package_manager::Error::Io {
                    operation: "test_all_family_url_declarations",
                    source,
                })?;
        }
        let package_json = package_json(json!({
            "packageManager": format!("{name}@https://example.com/a@b")
        }));
        assert_eq!(
            JsPackageManager::get_package_manager(&repo_root, &package_json)?,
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

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(package_manager, JsPackageManager::npm());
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

        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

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
        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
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
        let err = JsPackageManager::parse_package_manager_string(declaration).unwrap_err();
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

        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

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

        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        assert!(matches!(err, Error::MissingPackageManager));
        assert!(err.to_string().contains("devEngines.packageManager"));
        Ok(())
    }

    #[test]
    fn test_read_or_detect_does_not_infer_missing_declarations() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_read_or_detect_does_not_infer_missing_declarations",
                source,
            },
        )?;
        let package_json = package_json(json!({}));

        let err = JsPackageManager::read_or_detect_package_manager(&package_json, &repo_root)
            .unwrap_err();
        assert!(matches!(err, Error::MissingPackageManager));

        let err = JsPackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)
            .unwrap_err();
        assert!(matches!(err, Error::MissingPackageManager));
        Ok(())
    }

    #[test]
    fn package_manager_info_displays_raw_declaration_not_compatibility_name() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let cases = [
            ("pnpm@10.0.0", JsPackageManager::pnpm9(), "pnpm@10.0.0"),
            ("pnpm@11.0.0", JsPackageManager::pnpm9(), "pnpm@11.0.0"),
            ("pnpm@12.0.0", JsPackageManager::pnpm9(), "pnpm@12.0.0"),
            (
                "pnpm@12.0.0+sha512.abc",
                JsPackageManager::pnpm9(),
                "pnpm@12.0.0+sha512.abc",
            ),
            ("yarn@4.5.0", JsPackageManager::berry(), "yarn@4.5.0"),
        ];
        for (declaration, expected_manager, expected_display) in cases {
            let package_json = package_json(json!({"packageManager": declaration}));
            assert_eq!(
                JsPackageManager::get_package_manager(&repo_root, &package_json)?,
                expected_manager,
                "{declaration}"
            );
            let info =
                JsPackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)?;
            assert_eq!(info.to_string(), expected_display, "{declaration}");
            assert_eq!(
                JsPackageManager::read_or_detect_package_manager(&package_json, &repo_root)?,
                expected_manager,
                "{declaration}"
            );
        }

        let prerelease = package_json(json!({"packageManager": "pnpm@12.0.0-alpha.1"}));
        let prerelease_manager = JsPackageManager::get_package_manager(&repo_root, &prerelease)?;
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager_info(&prerelease, &repo_root)?
                .to_string(),
            "pnpm@12.0.0-alpha.1"
        );
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager(&prerelease, &repo_root)?,
            prerelease_manager
        );

        let range = dev_engines_package_manager(json!("pnpm"), json!("^12.0.0"));
        assert_eq!(
            JsPackageManager::get_package_manager(&repo_root, &range)?,
            JsPackageManager::pnpm9()
        );
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager_info(&range, &repo_root)?.to_string(),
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
            JsPackageManager::get_package_manager(&repo_root, &package_json)?,
            JsPackageManager::pnpm()
        );
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)?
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
            .create_with_contents("lockfileVersion: '9.0'\n")
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "url_and_rejected_declaration_display_omit_version",
                source,
            })?;

        let url = package_json(json!({
            "packageManager": "pnpm@https://registry.npmjs.org/pnpm/-/pnpm-12.0.0.tgz"
        }));
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager_info(&url, &repo_root)?.to_string(),
            "pnpm"
        );
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager(&url, &repo_root)?,
            JsPackageManager::pnpm()
        );

        let rejected = package_json(json!({"packageManager": "pnpm@latest"}));
        assert!(JsPackageManager::get_package_manager(&repo_root, &rejected).is_err());
        let rejected_info =
            JsPackageManager::read_or_detect_package_manager_info(&rejected, &repo_root)?;
        assert_eq!(rejected_info.to_string(), "pnpm");
        assert_eq!(
            JsPackageManager::read_or_detect_package_manager(&rejected, &repo_root)?,
            JsPackageManager::pnpm()
        );
        Ok(())
    }

    #[test]
    fn dev_engines_invalid_range_does_not_fall_back_to_lockfile() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "dev_engines_invalid_range_does_not_fall_back_to_lockfile",
                source,
            })?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!(">=9.0.0"));

        let err = JsPackageManager::read_or_detect_package_manager_info(&package_json, &repo_root)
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
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_native_nub_lockfile_does_not_affect_existing_lockfile_detection",
                source,
            },
        )?;

        assert_eq!(
            JsPackageManager::detect_package_manager(&repo_root)?,
            JsPackageManager::npm()
        );

        std::fs::remove_file(repo_root.join_component(npm::LOCKFILE).as_std_path()).map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_native_nub_lockfile_does_not_affect_existing_lockfile_detection",
                source,
            },
        )?;
        std::fs::write(
            repo_root.join_component(pnpm::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_native_nub_lockfile_does_not_affect_existing_lockfile_detection",
            source,
        })?;

        assert_eq!(
            JsPackageManager::detect_package_manager(&repo_root)?,
            JsPackageManager::pnpm()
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_native_nub_lockfile_is_ignored_by_detection",
            source,
        })?;
        std::fs::write(
            repo_root.join_component(pnpm::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_native_nub_lockfile_is_ignored_by_detection",
            source,
        })?;

        assert_eq!(
            JsPackageManager::detect_package_manager(&repo_root)?,
            JsPackageManager::pnpm()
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
        assert!(!JsPackageManager::pnpm9().link_workspace_packages(&repo_root, &RepoFiles::new()));
        assert!(
            JsPackageManager::nub(JsPackageManager::pnpm9().lockfile_format())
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_native_aube_lockfile_detects_aube",
            source,
        })?;

        assert_eq!(
            JsPackageManager::detect_package_manager(&repo_root)?,
            JsPackageManager::aube(JsPackageManager::pnpm9().lockfile_format())
        );
        Ok(())
    }

    #[test]
    fn test_dev_engines_aube_native_workspace_file() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::create_dir_all(repo_root.join_components(&["apps", "web"]).as_std_path())
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_aube_native_workspace_file",
                source,
            })?;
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_aube_native_workspace_file",
            source,
        })?;
        std::fs::write(
            repo_root
                .join_components(&["apps", "web", "package.json"])
                .as_std_path(),
            r#"{"name":"web"}"#,
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_aube_native_workspace_file",
            source,
        })?;
        std::fs::write(
            repo_root
                .join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - apps/*\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_aube_native_workspace_file",
            source,
        })?;
        std::fs::write(
            repo_root.join_component(aube::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_aube_native_workspace_file",
            source,
        })?;
        let package_json = PackageJson::load(&repo_root.join_component("package.json"))?;

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;
        let found: HashSet<AbsoluteSystemPathBuf> =
            HashSet::from_iter(package_manager.get_package_jsons(&repo_root, &RepoFiles::new())?);

        assert_eq!(
            package_manager,
            JsPackageManager::aube(JsPackageManager::pnpm9().lockfile_format())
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
        repo_root
            .join_component(pnpm::LOCKFILE)
            .create()
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_nub_matches_underlying_pnpm_lockfile",
                source,
            })?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.1.0"));

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(
            package_manager,
            JsPackageManager::nub(JsPackageManager::pnpm().lockfile_format())
        );
        Ok(())
    }

    #[test]
    fn test_dev_engines_nub_native_lockfile_uses_package_json_workspaces() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::create_dir_all(repo_root.join_components(&["apps", "web"]).as_std_path())
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_nub_native_lockfile_uses_package_json_workspaces",
                source,
            })?;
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_nub_native_lockfile_uses_package_json_workspaces",
            source,
        })?;
        std::fs::write(
            repo_root
                .join_components(&["apps", "web", "package.json"])
                .as_std_path(),
            r#"{"name":"web"}"#,
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_nub_native_lockfile_uses_package_json_workspaces",
            source,
        })?;
        std::fs::write(
            repo_root.join_component(nub::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_dev_engines_nub_native_lockfile_uses_package_json_workspaces",
            source,
        })?;
        let package_json = PackageJson::load(&repo_root.join_component("package.json"))?;

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;
        let found: HashSet<AbsoluteSystemPathBuf> =
            HashSet::from_iter(package_manager.get_package_jsons(&repo_root, &RepoFiles::new())?);

        assert_eq!(
            package_manager,
            JsPackageManager::nub(JsPackageManager::pnpm9().lockfile_format())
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
        repo_root
            .join_component(bun::LOCKFILE)
            .create()
            .map_err(|source| crate::package_manager::Error::Io {
                operation:
                    "test_dev_engines_nub_prefers_selected_bun_lockfile_over_native_lockfile",
                source,
            })?;
        repo_root
            .join_component(nub::LOCKFILE)
            .create_with_contents("lockfileVersion: '9.0'\n")
            .map_err(|source| crate::package_manager::Error::Io {
                operation:
                    "test_dev_engines_nub_prefers_selected_bun_lockfile_over_native_lockfile",
                source,
            })?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.6.0"));

        let package_manager = JsPackageManager::get_package_manager(&repo_root, &package_json)?;

        assert_eq!(
            package_manager,
            JsPackageManager::nub(JsPackageManager::bun().lockfile_format())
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
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_package_manager_lockfile_mismatch",
                source,
            },
        )?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!("9.12.3"));

        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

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
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_package_manager_multiple_lockfiles",
                source,
            },
        )?;
        std::fs::write(repo_root.join_component(pnpm::LOCKFILE).as_std_path(), "").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_dev_engines_package_manager_multiple_lockfiles",
                source,
            },
        )?;
        let package_json = dev_engines_package_manager(json!("pnpm"), json!("9.12.3"));

        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();

        assert!(matches!(err, Error::MultiplePackageManagers { .. }));
        Ok(())
    }

    #[test]
    fn test_vlt_lockfile_is_detected() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        std::fs::write(repo_root.join_component(vlt::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_vlt_lockfile_is_detected",
                source,
            },
        )?;

        assert_eq!(
            JsPackageManager::detect_package_manager(&repo_root)?,
            JsPackageManager::vlt()
        );

        // a declaration has to agree with it
        let package_json = dev_engines_package_manager(json!("npm"), json!("10.5.0"));
        let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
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
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_vlt_lockfile_next_to_another_lockfile",
                source,
            },
        )?;
        std::fs::write(repo_root.join_component(vlt::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_vlt_lockfile_next_to_another_lockfile",
                source,
            },
        )?;

        // Two lockfiles do not say which package manager is in use, whether
        // the question is asked without a declaration or to check
        // `devEngines.packageManager`.
        for declared in ["npm", "vlt"] {
            let package_json = dev_engines_package_manager(json!(declared), json!("10.5.0"));
            let err = JsPackageManager::get_package_manager(&repo_root, &package_json).unwrap_err();
            assert!(matches!(
                err,
                Error::MultiplePackageManagers { managers } if managers == ["npm", "vlt"]
            ));
        }
        let err = JsPackageManager::detect_package_manager(&repo_root).unwrap_err();
        assert!(matches!(
            err,
            Error::MultiplePackageManagers { managers } if managers == ["npm", "vlt"]
        ));

        // the `packageManager` field settles it without looking at lockfiles
        let mut package_json = PackageJson::default();
        for (declared, expected) in [
            ("npm@10.5.0", JsPackageManager::npm()),
            ("vlt@1.9.0", JsPackageManager::vlt()),
        ] {
            package_json.package_manager = Some(Spanned::new(declared.to_string()));
            assert_eq!(
                JsPackageManager::get_package_manager(&repo_root, &package_json)?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn test_vlt_workspace_configuration() -> Result<(), Error> {
        let (_dir, repo_root) = temp_repo_root()?;
        let vlt = JsPackageManager::vlt();
        let repo_files = RepoFiles::new();
        let write = |file: &str, contents: &str| {
            std::fs::write(repo_root.join_component(file).as_std_path(), contents)
        };
        assert_eq!(
            vlt.workspace_membership_paths(),
            ["vlt.json", "pnpm-workspace.yaml"]
        );

        // a single package: nothing declares workspaces
        write("package.json", "{}").map_err(|source| crate::package_manager::Error::Io {
            operation: "test_vlt_workspace_configuration",
            source,
        })?;
        assert!(matches!(
            vlt.get_workspace_globs(&repo_root, &repo_files),
            Err(Error::Workspace(_))
        ));
        assert_eq!(
            vlt.workspace_configuration_paths(&repo_root, &repo_files)?,
            ["vlt.json"]
        );

        // the fallback of the fallback is carried along while it is in use
        write("pnpm-workspace.yaml", "packages:\n  - \"packages/*\"\n").map_err(|source| {
            crate::package_manager::Error::Io {
                operation: "test_vlt_workspace_configuration",
                source,
            }
        })?;
        assert_eq!(
            vlt.workspace_configuration_paths(&repo_root, &repo_files)?,
            ["vlt.json", "pnpm-workspace.yaml"]
        );
        assert_eq!(
            vlt.workspace_glob_source(&repo_root, &repo_files),
            repo_root.join_component("pnpm-workspace.yaml")
        );
        write("package.json", r#"{"workspaces": ["packages/*"]}"#).map_err(|source| {
            crate::package_manager::Error::Io {
                operation: "test_vlt_workspace_configuration",
                source,
            }
        })?;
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
        write("vlt.json", r#"{"workspaces": ["packages/*"],}"#).map_err(|source| {
            crate::package_manager::Error::Io {
                operation: "test_vlt_workspace_configuration",
                source,
            }
        })?;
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
            (JsPackageManager::bun(), true),
            (JsPackageManager::vlt(), true),
            (
                JsPackageManager::nub(JsPackageManager::bun().lockfile_format()),
                true,
            ),
            (JsPackageManager::npm(), false),
            (JsPackageManager::pnpm9(), false),
            (JsPackageManager::berry(), false),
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
        std::fs::write(repo_root.join_component(npm::LOCKFILE).as_std_path(), "{}").map_err(
            |source| crate::package_manager::Error::Io {
                operation: "test_allow_no_package_manager_bypasses_dev_engines_validation",
                source,
            },
        )?;
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{"workspaces":[]}"#,
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_allow_no_package_manager_bypasses_dev_engines_validation",
            source,
        })?;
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

        assert_eq!(response.package_manager, JsPackageManager::npm());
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_allow_no_package_manager_uses_valid_dev_engines_nub",
            source,
        })?;
        std::fs::write(
            repo_root.join_component(nub::LOCKFILE).as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_allow_no_package_manager_uses_valid_dev_engines_nub",
            source,
        })?;
        let package_json = dev_engines_package_manager(json!("nub"), json!("0.2.10"));
        let mut builder = LocalPackageDiscoveryBuilder::new(repo_root, None, Some(package_json));
        builder.with_allow_no_package_manager(true);

        let discovery = builder.build()?;
        let response = discovery.discover_packages().await.unwrap();

        assert_eq!(
            response.package_manager,
            JsPackageManager::nub(JsPackageManager::pnpm9().lockfile_format())
        );
        Ok(())
    }

    #[test]
    fn test_read_yarn_url_package_manager_from_lockfile() -> Result<(), Error> {
        let dir = TempDir::new().map_err(|source| crate::package_manager::Error::Io {
            operation: "test_read_yarn_url_package_manager_from_lockfile",
            source,
        })?;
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_read_yarn_url_package_manager_from_lockfile",
            source,
        })?;
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::berry());

        std::fs::write(
            lockfile_path.as_std_path(),
            "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn lockfile \
             v1\n",
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_read_yarn_url_package_manager_from_lockfile",
            source,
        })?;
        let package_manager = JsPackageManager::get_package_manager(repo_root, &package_json)?;
        assert_eq!(package_manager, JsPackageManager::yarn());

        Ok(())
    }

    #[test]
    fn test_read_yarn_url_package_manager_errors_on_unrecognized_lockfile() -> Result<(), Error> {
        let dir = TempDir::new().map_err(|source| crate::package_manager::Error::Io {
            operation: "test_read_yarn_url_package_manager_errors_on_unrecognized_lockfile",
            source,
        })?;
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let package_json = PackageJson {
            package_manager: Some(Spanned::new("yarn@https://example.com/yarn.js".to_string())),
            ..Default::default()
        };
        let lockfile_path = repo_root.join_component(yarn::LOCKFILE);
        std::fs::write(lockfile_path.as_std_path(), "not a yarn lockfile\n").map_err(|source| {
            crate::package_manager::Error::Io {
                operation: "test_read_yarn_url_package_manager_errors_on_unrecognized_lockfile",
                source,
            }
        })?;

        let err = JsPackageManager::get_package_manager(repo_root, &package_json).unwrap_err();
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
        )
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "test_workspace_globs_leading_dot_slash_normalized",
            source,
        })?;

        let pm = JsPackageManager::npm();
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

    #[test_case(JsPackageManager::npm())]
    #[test_case(JsPackageManager::yarn())]
    #[test_case(JsPackageManager::bun())]
    #[test_case(JsPackageManager::vlt())]
    fn test_link_workspace_packages_enabled_by_default(pm: JsPackageManager) {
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

        let package_manager = JsPackageManager::aube(JsPackageManager::pnpm9().lockfile_format());

        assert!(package_manager.link_workspace_packages(repo_root, &RepoFiles::new()));
    }
    #[test]
    fn test_package_json_error_forwards_parse_diagnostic() {
        let inner = PackageJson::load_from_str("{", "package.json").unwrap_err();
        let err = Error::from(inner);

        assert!(matches!(err, Error::PackageJson(_)));
        assert_eq!(
            err.code().map(|code| code.to_string()),
            Some("package_json_parse_error".to_string())
        );
        assert!(
            err.related()
                .is_some_and(|mut related| related.next().is_some())
        );
        assert_eq!(err.to_string(), "Unable to parse package.json.");
    }
}
