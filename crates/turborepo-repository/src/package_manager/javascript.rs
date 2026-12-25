//! The JavaScript package manager, composed from the questions it answers.
//!
//! [`JsPackageManager`] holds one value per question: which binary to run
//! ([`Family`]), which lockfile format to parse ([`LockfileFormat`]), and where
//! the workspaces are listed ([`WorkspaceSource`]). [`LockfileFormat`] owns
//! reading, parsing, and pruning lockfiles, and [`WorkspaceSource`] owns
//! reading the workspaces.

use std::fs;

use serde::Deserialize;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_METADATA_FILE_BYTES, RelativeUnixPath,
};
use turborepo_lockfiles::Lockfile;
use turborepo_package_manager::Family;

use super::{
    Error, aube, bun, npm, npmrc, nub,
    pnpm::{self, PnpmVersion},
    vlt, yarn, yarnrc,
};
use crate::{package_json::PackageJson, repo_files::RepoFiles, workspaces::WorkspaceGlobs};

/// Which lockfile a package manager reads, parses, and prunes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileFormat {
    /// pnpm's, whose schema differs between the supported registry majors.
    Pnpm(PnpmVersion),
    Npm,
    /// Yarn 1.
    Yarn,
    /// Yarn 2 and later.
    Berry,
    Bun,
    Vlt,
}

impl LockfileFormat {
    /// The file this format is stored in.
    pub fn lockfile_name(self) -> &'static str {
        match self {
            LockfileFormat::Pnpm(_) => pnpm::LOCKFILE,
            LockfileFormat::Npm => npm::LOCKFILE,
            LockfileFormat::Yarn | LockfileFormat::Berry => yarn::LOCKFILE,
            LockfileFormat::Bun => bun::LOCKFILE,
            LockfileFormat::Vlt => vlt::LOCKFILE,
        }
    }

    /// The default lockfile path for this format inside `repo_root`.
    pub fn lockfile_path(self, repo_root: &AbsoluteSystemPath) -> AbsoluteSystemPathBuf {
        repo_root.join_component(self.lockfile_name())
    }

    /// Whether this format is in the pnpm lockfile family.
    pub const fn is_pnpm(self) -> bool {
        matches!(self, LockfileFormat::Pnpm(_))
    }

    /// Whether two formats belong to the same lockfile family. All pnpm
    /// majors share one family; every other format matches only itself.
    pub fn same_family(self, other: Self) -> bool {
        matches!((self, other), (Self::Pnpm(_), Self::Pnpm(_))) || self == other
    }

    /// Whether a frozen install requires every workspace named in
    /// `devDependencies` to stay present.
    pub fn requires_dev_workspaces_on_install(self) -> bool {
        matches!(self, LockfileFormat::Bun | LockfileFormat::Vlt)
    }

    /// Read `.yarnrc.yml` when this format uses it (Yarn Berry).
    pub fn read_yarnrc(
        self,
        root_path: &AbsoluteSystemPath,
    ) -> Result<Option<yarnrc::YarnRc>, yarnrc::Error> {
        matches!(self, LockfileFormat::Berry)
            .then(|| yarnrc::YarnRc::from_file(root_path))
            .transpose()
    }

    #[tracing::instrument(skip(self, root_package_json, repo_files))]
    pub fn read_lockfile(
        self,
        root_path: &AbsoluteSystemPath,
        root_package_json: &PackageJson,
        repo_files: &RepoFiles,
    ) -> Result<Box<dyn Lockfile>, Error> {
        self.read_lockfile_with_globs(root_path, root_package_json, repo_files, None)
    }

    #[tracing::instrument(skip(self, root_package_json, repo_files, globs))]
    pub(crate) fn read_lockfile_with_globs(
        self,
        root_path: &AbsoluteSystemPath,
        root_package_json: &PackageJson,
        repo_files: &RepoFiles,
        globs: Option<&WorkspaceGlobs>,
    ) -> Result<Box<dyn Lockfile>, Error> {
        if let LockfileFormat::Pnpm(version) = self
            && let Some(lockfile) =
                self.try_read_pnpm_per_workspace_lockfiles(version, root_path, repo_files, globs)?
        {
            return Ok(lockfile);
        }

        let lockfile_path = self.lockfile_path(root_path);
        let contents = lockfile_path
            .read_bounded(MAX_METADATA_FILE_BYTES)
            .map_err(|_| Error::LockfileMissing(lockfile_path.clone()))?;

        let yarnrc = self.read_yarnrc(root_path)?;

        self.parse_lockfile(root_package_json, &contents, yarnrc)
    }

    #[tracing::instrument(skip(self, root_package_json, contents, yarnrc))]
    pub fn parse_lockfile(
        self,
        root_package_json: &PackageJson,
        contents: &[u8],
        yarnrc: Option<yarnrc::YarnRc>,
    ) -> Result<Box<dyn Lockfile>, Error> {
        Ok(match self {
            LockfileFormat::Npm => Box::new(turborepo_lockfiles::NpmLockfile::load(contents)?),
            LockfileFormat::Pnpm(_) => {
                Box::new(turborepo_lockfiles::PnpmLockfile::from_bytes(contents)?)
            }
            LockfileFormat::Yarn => {
                Box::new(turborepo_lockfiles::Yarn1Lockfile::from_bytes(contents)?)
            }
            LockfileFormat::Bun => {
                Box::new(turborepo_lockfiles::BunLockfile::from_bytes(contents)?)
            }
            LockfileFormat::Vlt => Box::new(turborepo_lockfiles::VltLockfile::load(contents)?),
            LockfileFormat::Berry => {
                // Take ownership of yarnrc fields to avoid cloning.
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
        })
    }

    pub fn prune_patched_packages<R: AsRef<RelativeUnixPath>>(
        self,
        package_json: &PackageJson,
        patches: &[R],
        repo_root: &AbsoluteSystemPath,
    ) -> PackageJson {
        match self {
            LockfileFormat::Berry => yarn::prune_patches(package_json, patches),
            LockfileFormat::Pnpm(_) => pnpm::prune_patches(package_json, patches, repo_root),
            LockfileFormat::Bun => bun::prune_patches(package_json, patches),
            LockfileFormat::Npm => npm::prune_patches(package_json, patches),
            LockfileFormat::Yarn => unreachable!("yarn 1 doesn't have a concept of patches"),
            LockfileFormat::Vlt => unreachable!("vlt doesn't have a concept of patches"),
        }
    }

    /// When pnpm is configured with `shared-workspace-lockfile=false`, each
    /// workspace gets its own `pnpm-lock.yaml`. Reads and merges them into a
    /// single lockfile, or returns `None` when shared lockfile mode is active.
    #[expect(
        clippy::expect_used,
        reason = "workspace package.json paths have parents inside the repository"
    )]
    fn try_read_pnpm_per_workspace_lockfiles(
        self,
        version: PnpmVersion,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
        globs: Option<&WorkspaceGlobs>,
    ) -> Result<Option<Box<dyn Lockfile>>, Error> {
        let npmrc = npmrc::NpmRc::from_file(root_path)
            .inspect_err(|e| tracing::debug!("unable to read npmrc: {e}"))
            .unwrap_or_default();

        // shared-workspace-lockfile defaults to true.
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

        let globs = match globs {
            Some(globs) => globs.clone(),
            None => JsPackageManager::new(Family::Pnpm, LockfileFormat::Pnpm(version))
                .get_workspace_globs(root_path, repo_files)?,
        };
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
                        Error::Io {
                            operation: "read_workspace_lockfile",
                            source: std::io::Error::other(format!(
                                "Failed to read {ws_lockfile_path}"
                            )),
                        }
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
}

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

/// One file that can list a repository's workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceFile {
    /// The root `package.json`, whose `workspaces` field lists them.
    PackageJson,
    /// A file in the repository root in `pnpm-workspace.yaml`'s format.
    PnpmWorkspace(&'static str),
    /// `vlt.json`, then the root `package.json`, then `pnpm-workspace.yaml`,
    /// in the shapes vlt reads. The first that declares workspaces lists them.
    Vlt,
}

impl WorkspaceFile {
    /// The file this names, relative to the repository root.
    fn path(self) -> &'static str {
        match self {
            WorkspaceFile::PackageJson => "package.json",
            WorkspaceFile::PnpmWorkspace(path) => path,
            WorkspaceFile::Vlt => vlt::WORKSPACE_CONFIGURATION_PATH,
        }
    }

    /// The files besides the package manifests this can read.
    fn membership_paths(self) -> Vec<&'static str> {
        match self {
            WorkspaceFile::PackageJson => Vec::new(),
            WorkspaceFile::PnpmWorkspace(path) => vec![path],
            WorkspaceFile::Vlt => vec![
                vlt::WORKSPACE_CONFIGURATION_PATH,
                pnpm::WORKSPACE_CONFIGURATION_PATH,
            ],
        }
    }

    /// The files of [`Self::membership_paths`] the install reads, given the
    /// file the source reads the workspaces from.
    fn carried_paths(self, read: &'static str) -> Vec<&'static str> {
        match self {
            WorkspaceFile::PackageJson => Vec::new(),
            WorkspaceFile::PnpmWorkspace(path) => {
                if path == read {
                    vec![path]
                } else {
                    Vec::new()
                }
            }
            WorkspaceFile::Vlt if read == pnpm::WORKSPACE_CONFIGURATION_PATH => vec![
                vlt::WORKSPACE_CONFIGURATION_PATH,
                pnpm::WORKSPACE_CONFIGURATION_PATH,
            ],
            WorkspaceFile::Vlt => vec![vlt::WORKSPACE_CONFIGURATION_PATH],
        }
    }
}

/// Where a package manager reads a repository's workspaces.
///
/// The files are candidates in the repository root, read in order: the first
/// one that exists lists the workspaces. One value therefore names the file
/// that is read, the files besides the package manifests that can change which
/// packages the repository has, and the files a copy of the repository has to
/// carry along.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceSource {
    files: &'static [WorkspaceFile],
}

/// One read of a workspace source: the configured workspace globs and any
/// `pnpm-workspace.yaml` that read.
#[derive(Debug)]
pub(crate) struct WorkspaceRead {
    pub globs: Result<Option<Vec<String>>, Error>,
    pub pnpm: Option<pnpm::PnpmWorkspaceFile>,
}

impl WorkspaceSource {
    const PACKAGE_JSON: Self = Self {
        files: &[WorkspaceFile::PackageJson],
    };
    const PNPM: Self = Self {
        files: &[WorkspaceFile::PnpmWorkspace(
            pnpm::WORKSPACE_CONFIGURATION_PATH,
        )],
    };
    /// nub reads pnpm's workspace file only when its lockfile is pnpm's.
    const NUB_OVER_PNPM: Self = Self {
        files: &[
            WorkspaceFile::PnpmWorkspace(pnpm::WORKSPACE_CONFIGURATION_PATH),
            WorkspaceFile::PackageJson,
        ],
    };
    const AUBE: Self = Self {
        files: &[
            WorkspaceFile::PnpmWorkspace(aube::WORKSPACE_CONFIGURATION_PATH),
            WorkspaceFile::PackageJson,
        ],
    };
    /// aube reads pnpm's workspace file when it has one of its own absent and
    /// its lockfile is pnpm's.
    const AUBE_OVER_PNPM: Self = Self {
        files: &[
            WorkspaceFile::PnpmWorkspace(aube::WORKSPACE_CONFIGURATION_PATH),
            WorkspaceFile::PnpmWorkspace(pnpm::WORKSPACE_CONFIGURATION_PATH),
            WorkspaceFile::PackageJson,
        ],
    };
    const VLT: Self = Self {
        files: &[WorkspaceFile::Vlt],
    };

    /// Derive the workspace source from the two questions it depends on: the
    /// manager's family and the lockfile format it reads.
    const fn for_manager(family: Family, lockfile_format: LockfileFormat) -> Self {
        match family {
            Family::Pnpm => Self::PNPM,
            Family::Nub => {
                if lockfile_format.is_pnpm() {
                    Self::NUB_OVER_PNPM
                } else {
                    Self::PACKAGE_JSON
                }
            }
            Family::Aube => {
                if lockfile_format.is_pnpm() {
                    Self::AUBE_OVER_PNPM
                } else {
                    Self::AUBE
                }
            }
            Family::Vlt => Self::VLT,
            Family::Npm | Family::Yarn | Family::Bun => Self::PACKAGE_JSON,
        }
    }

    /// The path of the file this source names first, relative to the
    /// repository root.
    pub fn path(self) -> &'static str {
        self.files[0].path()
    }

    /// The file this repository reads the workspaces from.
    pub fn read_path(self, root_path: &AbsoluteSystemPath, repo_files: &RepoFiles) -> &'static str {
        for file in self.files {
            match file {
                WorkspaceFile::PackageJson => return file.path(),
                WorkspaceFile::PnpmWorkspace(path) => {
                    if root_path.join_component(path).exists() {
                        return path;
                    }
                }
                WorkspaceFile::Vlt => {
                    return vlt::get_configured_workspaces(root_path, repo_files)
                        .ok()
                        .flatten()
                        .map_or(file.path(), |workspaces| workspaces.source);
                }
            }
        }
        self.path()
    }

    /// The file that configures this manager's workspaces, when it has one of
    /// its own besides the root `package.json`.
    pub fn configuration_path(self) -> Option<&'static str> {
        match self.files.first() {
            Some(WorkspaceFile::PackageJson) => None,
            file => file.map(|file| file.path()),
        }
    }

    /// Every file besides the package manifests that can change which
    /// packages the repository has.
    pub fn membership_paths(self) -> Vec<&'static str> {
        self.files
            .iter()
            .flat_map(|file| file.membership_paths())
            .collect()
    }

    /// The files of [`Self::membership_paths`] that this repository's install
    /// reads, for a copy of the repository to carry along.
    pub fn configuration_paths(
        self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Vec<&'static str> {
        let read = self.read_path(root_path, repo_files);
        self.files
            .iter()
            .flat_map(|candidate| candidate.carried_paths(read))
            .collect()
    }

    /// Read this source once: the configured workspace globs and the parsed
    /// pnpm workspace file when one was read.
    pub(crate) fn read(
        self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> WorkspaceRead {
        for file in self.files {
            match file {
                WorkspaceFile::PackageJson => {
                    return WorkspaceRead {
                        globs: package_json_globs(root_path),
                        pnpm: None,
                    };
                }
                WorkspaceFile::PnpmWorkspace(path) => {
                    if root_path.join_component(path).exists() {
                        let pnpm = pnpm::read_workspace_file(root_path, path);
                        let globs = Ok(pnpm.as_ref().and_then(pnpm::PnpmWorkspaceFile::packages));
                        return WorkspaceRead { globs, pnpm };
                    }
                }
                WorkspaceFile::Vlt => {
                    return match vlt::get_configured_workspaces_with_pnpm(root_path, repo_files) {
                        Ok((workspaces, pnpm)) => WorkspaceRead {
                            globs: Ok(workspaces
                                .map(|workspaces| workspaces.globs)
                                .filter(|globs| !globs.is_empty())),
                            pnpm,
                        },
                        Err(error) => WorkspaceRead {
                            globs: Err(error),
                            pnpm: None,
                        },
                    };
                }
            }
        }
        WorkspaceRead {
            globs: Ok(None),
            pnpm: None,
        }
    }

    /// The globs this source declares, or `None` when it declares none.
    pub fn configured_globs(
        self,
        root_path: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<Option<Vec<String>>, Error> {
        self.read(root_path, repo_files).globs
    }
}

/// The workspaces a root `package.json`'s `workspaces` field lists.
fn package_json_globs(root_path: &AbsoluteSystemPath) -> Result<Option<Vec<String>>, Error> {
    let package_json_text =
        fs::read_to_string(root_path.join_component("package.json")).map_err(|source| {
            crate::package_manager::Error::Io {
                operation: "package_json_globs",
                source,
            }
        })?;
    let package_json: PackageJsonWorkspaces = match serde_json::from_str(&package_json_text) {
        Ok(package_json) => package_json,
        Err(_) => return Ok(None),
    };
    if package_json.workspaces.as_ref().is_empty() {
        Ok(None)
    } else {
        Ok(Some(package_json.workspaces.into()))
    }
}

/// One package manager, one field per question it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsPackageManager {
    family: Family,
    lockfile_format: LockfileFormat,
    workspace_source: WorkspaceSource,
}

impl JsPackageManager {
    /// Compose a package manager from its binary family and lockfile format.
    /// The workspace source follows from those two.
    pub const fn new(family: Family, lockfile_format: LockfileFormat) -> Self {
        Self {
            family,
            lockfile_format,
            workspace_source: WorkspaceSource::for_manager(family, lockfile_format),
        }
    }

    pub const fn npm() -> Self {
        Self::new(Family::Npm, LockfileFormat::Npm)
    }

    pub const fn pnpm() -> Self {
        Self::new(Family::Pnpm, LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8))
    }

    pub const fn pnpm6() -> Self {
        Self::new(Family::Pnpm, LockfileFormat::Pnpm(PnpmVersion::Pnpm6))
    }

    pub const fn pnpm9() -> Self {
        Self::new(Family::Pnpm, LockfileFormat::Pnpm(PnpmVersion::Pnpm9))
    }

    pub const fn yarn() -> Self {
        Self::new(Family::Yarn, LockfileFormat::Yarn)
    }

    pub const fn berry() -> Self {
        Self::new(Family::Yarn, LockfileFormat::Berry)
    }

    pub const fn bun() -> Self {
        Self::new(Family::Bun, LockfileFormat::Bun)
    }

    pub const fn vlt() -> Self {
        Self::new(Family::Vlt, LockfileFormat::Vlt)
    }

    /// A wrapper manager that runs its own binary over another manager's
    /// lockfile format.
    pub const fn nub(lockfile_format: LockfileFormat) -> Self {
        Self::new(Family::Nub, lockfile_format)
    }

    pub const fn aube(lockfile_format: LockfileFormat) -> Self {
        Self::new(Family::Aube, lockfile_format)
    }

    /// The binary to run.
    pub fn family(&self) -> Family {
        self.family
    }

    /// The lockfile to read, parse, and prune.
    pub fn lockfile_format(&self) -> LockfileFormat {
        self.lockfile_format
    }

    /// Where the workspaces are listed.
    pub fn workspace_source(&self) -> WorkspaceSource {
        self.workspace_source
    }

    fn native_lockfile_path(
        &self,
        repo_root: &AbsoluteSystemPath,
    ) -> Option<AbsoluteSystemPathBuf> {
        if !self.lockfile_format.is_pnpm() {
            return None;
        }
        match self.family {
            Family::Nub => nub::native_lockfile_path(repo_root),
            Family::Aube => {
                let path = repo_root.join_component(aube::LOCKFILE);
                path.exists().then_some(path)
            }
            Family::Npm | Family::Pnpm | Family::Yarn | Family::Bun | Family::Vlt => None,
        }
    }

    /// The lockfile path inside `repo_root`, accounting for wrapper managers
    /// (`nub`, `aube`) that store pnpm-format lockfiles under their own
    /// filename.
    pub fn lockfile_path(&self, repo_root: &AbsoluteSystemPath) -> AbsoluteSystemPathBuf {
        self.native_lockfile_path(repo_root)
            .unwrap_or_else(|| self.lockfile_format.lockfile_path(repo_root))
    }

    /// Read and parse the repository lockfile, preferring a wrapper manager's
    /// native pnpm-format lockfile when present.
    #[tracing::instrument(skip(self, root_package_json, repo_files))]
    pub fn read_lockfile(
        &self,
        root_path: &AbsoluteSystemPath,
        root_package_json: &PackageJson,
        repo_files: &RepoFiles,
    ) -> Result<Box<dyn Lockfile>, Error> {
        self.read_lockfile_with_globs(root_path, root_package_json, repo_files, None)
    }

    #[tracing::instrument(skip(self, root_package_json, repo_files, globs))]
    pub(crate) fn read_lockfile_with_globs(
        &self,
        root_path: &AbsoluteSystemPath,
        root_package_json: &PackageJson,
        repo_files: &RepoFiles,
        globs: Option<&WorkspaceGlobs>,
    ) -> Result<Box<dyn Lockfile>, Error> {
        if let Some(native_lockfile) = self.native_lockfile_path(root_path) {
            let contents = native_lockfile
                .read_bounded(MAX_METADATA_FILE_BYTES)
                .map_err(|source| crate::package_manager::Error::Io {
                    operation: "read_lockfile_with_globs",
                    source,
                })?;
            return self
                .lockfile_format
                .parse_lockfile(root_package_json, &contents, None);
        }
        self.lockfile_format.read_lockfile_with_globs(
            root_path,
            root_package_json,
            repo_files,
            globs,
        )
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use turbopath::RelativeUnixPathBuf;

    use super::*;

    const MINIMAL_NPM_LOCKFILE: &str = r#"{"name":"root","lockfileVersion":3,"packages":{"":{}}}"#;
    const MINIMAL_PNPM9_LOCKFILE: &str = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n";
    const MINIMAL_YARN1_LOCKFILE: &str =
        "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn lockfile v1\n";
    const MINIMAL_BERRY_LOCKFILE: &str = "__metadata:\n  version: 8\n  cacheKey: 10c0\n";
    const MINIMAL_BUN_LOCKFILE: &str =
        r#"{"lockfileVersion":0,"workspaces":{"":{"name":"root"}},"packages":{}}"#;
    const MINIMAL_VLT_LOCKFILE: &str =
        r#"{"lockfileVersion":1,"options":{},"nodes":{},"edges":{}}"#;

    #[test_case(JsPackageManager::berry(), "yarn", "yarn.lock", "package.json"; "berry")]
    #[test_case(JsPackageManager::npm(), "npm", "package-lock.json", "package.json"; "npm")]
    #[test_case(JsPackageManager::pnpm9(), "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm9")]
    #[test_case(JsPackageManager::pnpm(), "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm")]
    #[test_case(JsPackageManager::pnpm6(), "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm6")]
    #[test_case(JsPackageManager::yarn(), "yarn", "yarn.lock", "package.json"; "yarn")]
    #[test_case(JsPackageManager::bun(), "bun", "bun.lock", "package.json"; "bun")]
    #[test_case(JsPackageManager::vlt(), "vlt", "vlt-lock.json", "vlt.json"; "vlt")]
    #[test_case(
        JsPackageManager::nub(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
        "nub",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml";
        "nub over pnpm"
    )]
    #[test_case(
        JsPackageManager::nub(LockfileFormat::Npm),
        "nub",
        "package-lock.json",
        "package.json";
        "nub over npm"
    )]
    #[test_case(
        JsPackageManager::aube(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
        "aube",
        "pnpm-lock.yaml",
        "aube-workspace.yaml";
        "aube over pnpm"
    )]
    #[test_case(
        JsPackageManager::aube(LockfileFormat::Npm),
        "aube",
        "package-lock.json",
        "aube-workspace.yaml";
        "aube over npm"
    )]
    fn names_the_binary_the_lockfile_and_the_workspace_source(
        manager: JsPackageManager,
        family: &str,
        lockfile: &str,
        workspaces: &str,
    ) {
        assert_eq!(manager.family().name(), family);
        assert_eq!(manager.family().name(), manager.command());
        assert_eq!(manager.lockfile_format().lockfile_name(), lockfile);
        assert_eq!(
            manager.lockfile_format().lockfile_name(),
            manager.lockfile_name()
        );
        assert_eq!(manager.workspace_source().path(), workspaces);
        assert_eq!(
            manager.workspace_source().path(),
            manager
                .workspace_configuration_path()
                .unwrap_or("package.json")
        );
    }

    #[test]
    fn keeps_the_pnpm_major_each_variant_encodes() {
        for (manager, version) in [
            (JsPackageManager::pnpm6(), PnpmVersion::Pnpm6),
            (JsPackageManager::pnpm(), PnpmVersion::Pnpm7And8),
            (JsPackageManager::pnpm9(), PnpmVersion::Pnpm9),
        ] {
            assert_eq!(manager.lockfile_format(), LockfileFormat::Pnpm(version));
        }
    }

    #[test_case(LockfileFormat::Npm, MINIMAL_NPM_LOCKFILE; "npm")]
    #[test_case(LockfileFormat::Pnpm(PnpmVersion::Pnpm6), MINIMAL_PNPM9_LOCKFILE; "pnpm6")]
    #[test_case(LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8), MINIMAL_PNPM9_LOCKFILE; "pnpm")]
    #[test_case(LockfileFormat::Pnpm(PnpmVersion::Pnpm9), MINIMAL_PNPM9_LOCKFILE; "pnpm9")]
    #[test_case(LockfileFormat::Yarn, MINIMAL_YARN1_LOCKFILE; "yarn")]
    #[test_case(LockfileFormat::Berry, MINIMAL_BERRY_LOCKFILE; "berry")]
    #[test_case(LockfileFormat::Bun, MINIMAL_BUN_LOCKFILE; "bun")]
    #[test_case(LockfileFormat::Vlt, MINIMAL_VLT_LOCKFILE; "vlt")]
    fn reads_and_parses_each_lockfile_format(format: LockfileFormat, contents: &str) {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let path = format.lockfile_path(root);
        std::fs::write(path.as_std_path(), contents).unwrap();

        let root_pkg = PackageJson::default();
        let parsed = format
            .parse_lockfile(&root_pkg, contents.as_bytes(), None)
            .unwrap();
        let read = format
            .read_lockfile(root, &root_pkg, &RepoFiles::new())
            .unwrap();
        assert_eq!(parsed.encode().unwrap(), read.encode().unwrap());
    }

    #[test]
    fn pnpm_format_reads_per_workspace_lockfiles_when_unshared() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "a"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_component(".npmrc").as_std_path(),
            "shared-workspace-lockfile=false\n",
        )
        .unwrap();
        std::fs::write(
            root.join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::write(
            root.join_component(pnpm::LOCKFILE).as_std_path(),
            MINIMAL_PNPM9_LOCKFILE,
        )
        .unwrap();
        std::fs::write(
            root.join_components(&["packages", "a", "package.json"])
                .as_std_path(),
            r#"{"name":"a","dependencies":{"foo":"^1.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join_components(&["packages", "a", pnpm::LOCKFILE])
                .as_std_path(),
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      foo:\n        \
             specifier: ^1.0.0\n        version: 1.0.0\npackages:\n  foo@1.0.0:\n    resolution: \
             {integrity: sha512-foo}\nsnapshots:\n  foo@1.0.0: {}\n",
        )
        .unwrap();

        let format = LockfileFormat::Pnpm(PnpmVersion::Pnpm9);
        let lockfile = format
            .read_lockfile(root, &PackageJson::default(), &RepoFiles::new())
            .unwrap();
        let resolved = lockfile
            .resolve_package("packages/a", "foo", "^1.0.0")
            .unwrap()
            .expect("per-workspace pnpm lockfile entry should be merged");
        assert_eq!(resolved.version, "1.0.0");
    }

    #[test]
    fn prunes_patches_through_lockfile_format() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let keep = RelativeUnixPathBuf::new("patches/keep.patch").unwrap();
        let patches = [keep];

        let pnpm_pkg = PackageJson::from_value(json!({
            "name": "root",
            "pnpm": {
                "patchedDependencies": {
                    "keep@1.0.0": "patches/keep.patch",
                    "drop@1.0.0": "patches/drop.patch"
                }
            }
        }))
        .unwrap();
        let pruned_pnpm = LockfileFormat::Pnpm(PnpmVersion::Pnpm9)
            .prune_patched_packages(&pnpm_pkg, &patches, root);
        assert_eq!(
            pruned_pnpm
                .pnpm
                .unwrap()
                .patched_dependencies
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["keep@1.0.0"]
        );

        let berry_pkg = PackageJson::from_value(json!({
            "name": "root",
            "resolutions": {
                "keep@1.0.0": "patch:keep@npm%3A1.0.0#./patches/keep.patch",
                "drop@1.0.0": "patch:drop@npm%3A1.0.0#./patches/drop.patch"
            }
        }))
        .unwrap();
        let pruned_berry = LockfileFormat::Berry.prune_patched_packages(&berry_pkg, &patches, root);
        assert_eq!(
            pruned_berry
                .resolutions
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>(),
            vec!["keep@1.0.0"]
        );

        let npm_pkg = PackageJson::from_value(json!({
            "name": "root",
            "patchedDependencies": {
                "keep@1.0.0": "patches/keep.patch",
                "drop@1.0.0": "patches/drop.patch"
            }
        }))
        .unwrap();
        for format in [LockfileFormat::Npm, LockfileFormat::Bun] {
            let pruned = format.prune_patched_packages(&npm_pkg, &patches, root);
            assert_eq!(
                pruned
                    .patched_dependencies
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
                vec!["keep@1.0.0"]
            );
        }
    }

    #[test]
    fn aube_with_non_pnpm_format_ignores_native_aube_lockfile() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::write(
            root.join_component(aube::LOCKFILE).as_std_path(),
            MINIMAL_PNPM9_LOCKFILE,
        )
        .unwrap();
        std::fs::write(
            root.join_component(npm::LOCKFILE).as_std_path(),
            MINIMAL_NPM_LOCKFILE,
        )
        .unwrap();

        let aube_npm = JsPackageManager::aube(LockfileFormat::Npm);
        assert_eq!(
            aube_npm.lockfile_path(root),
            root.join_component(npm::LOCKFILE)
        );
        aube_npm
            .read_lockfile(root, &PackageJson::default(), &RepoFiles::new())
            .expect("non-pnpm aube must read package-lock.json instead of YAML aube-lock.yaml");

        let aube_pnpm = JsPackageManager::aube(LockfileFormat::Pnpm(PnpmVersion::Pnpm9));
        assert_eq!(
            aube_pnpm.lockfile_path(root),
            root.join_component(aube::LOCKFILE)
        );
        aube_pnpm
            .read_lockfile(root, &PackageJson::default(), &RepoFiles::new())
            .expect("pnpm aube should read native aube-lock.yaml");
    }

    #[test]
    fn same_family_groups_only_pnpm_majors() {
        assert!(
            LockfileFormat::Pnpm(PnpmVersion::Pnpm6)
                .same_family(LockfileFormat::Pnpm(PnpmVersion::Pnpm9))
        );
        assert!(LockfileFormat::Berry.same_family(LockfileFormat::Berry));
        assert!(!LockfileFormat::Yarn.same_family(LockfileFormat::Berry));
        assert!(!LockfileFormat::Npm.same_family(LockfileFormat::Vlt));
    }

    #[test]
    fn only_berry_format_reads_yarnrc() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::write(
            root.join_component(yarnrc::YARNRC_FILENAME).as_std_path(),
            "catalog:\n  foo: ^1.0.0\n",
        )
        .unwrap();

        let berry = LockfileFormat::Berry.read_yarnrc(root).unwrap();
        assert_eq!(
            berry
                .and_then(|rc| rc.catalog)
                .and_then(|catalog| catalog.get("foo").cloned()),
            Some("^1.0.0".to_string())
        );

        for format in [
            LockfileFormat::Npm,
            LockfileFormat::Pnpm(PnpmVersion::Pnpm9),
            LockfileFormat::Yarn,
            LockfileFormat::Bun,
            LockfileFormat::Vlt,
        ] {
            assert!(format.read_yarnrc(root).unwrap().is_none(), "{format:?}");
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

    fn workspaces_for(manager: JsPackageManager, workspaces: &str) -> Option<Vec<String>> {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::write(
            root.join_component("package.json").as_std_path(),
            format!("{{ \"workspaces\": {workspaces} }}"),
        )
        .unwrap();

        manager
            .workspace_source()
            .configured_globs(root, &RepoFiles::new())
            .unwrap()
    }

    #[test_case(JsPackageManager::npm(); "npm")]
    #[test_case(JsPackageManager::yarn(); "yarn")]
    #[test_case(JsPackageManager::berry(); "berry")]
    #[test_case(JsPackageManager::bun(); "bun")]
    #[test_case(JsPackageManager::nub(LockfileFormat::Npm); "nub")]
    #[test_case(JsPackageManager::aube(LockfileFormat::Npm); "aube")]
    fn package_json_workspaces_read_the_same_for_every_manager(manager: JsPackageManager) {
        let expected = Some(vec!["packages/**".to_string()]);
        assert_eq!(workspaces_for(manager, r#"["packages/**"]"#), expected);
        assert_eq!(
            workspaces_for(manager, r#"{ "packages": ["packages/**"] }"#),
            expected
        );
        assert_eq!(workspaces_for(manager, "[]"), None);
        assert_eq!(workspaces_for(manager, "\"packages/**\""), None);
    }

    #[test]
    fn aube_with_pnpm_lockfile_reads_pnpm_workspace_file_when_it_has_none_of_its_own() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::write(
            root.join_component("package.json").as_std_path(),
            r#"{"workspaces": ["npm/*"]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - pnpm/*\n",
        )
        .unwrap();

        let aube = JsPackageManager::aube(LockfileFormat::Pnpm(PnpmVersion::Pnpm9));
        let source = aube.workspace_source();
        let repo_files = RepoFiles::new();

        assert_eq!(
            source.configured_globs(root, &repo_files).unwrap(),
            Some(vec!["pnpm/*".to_string()])
        );
        assert_eq!(
            aube.workspace_glob_source(root, &repo_files),
            root.join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
        );
        assert_eq!(
            source.membership_paths(),
            [
                aube::WORKSPACE_CONFIGURATION_PATH,
                pnpm::WORKSPACE_CONFIGURATION_PATH
            ]
        );
        assert_eq!(
            source.configuration_paths(root, &repo_files),
            [pnpm::WORKSPACE_CONFIGURATION_PATH]
        );

        // aube's own workspace file wins over pnpm's when both are present.
        std::fs::write(
            root.join_component(aube::WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
            "packages:\n  - aube/*\n",
        )
        .unwrap();
        assert_eq!(
            source.configured_globs(root, &repo_files).unwrap(),
            Some(vec!["aube/*".to_string()])
        );
        assert_eq!(
            source.configuration_paths(root, &repo_files),
            [aube::WORKSPACE_CONFIGURATION_PATH]
        );
    }

    #[test]
    fn pnpm_workspace_file_keeps_its_own_missing_workspace_error() {
        let dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        std::fs::write(
            root.join_component("package.json").as_std_path(),
            r#"{"workspaces": ["npm/*"]}"#,
        )
        .unwrap();
        let repo_files = RepoFiles::new();

        for manager in [
            JsPackageManager::pnpm(),
            JsPackageManager::pnpm6(),
            JsPackageManager::pnpm9(),
        ] {
            assert_eq!(
                manager
                    .workspace_source()
                    .configured_globs(root, &repo_files)
                    .unwrap(),
                None,
                "{manager:?} does not read package.json workspaces"
            );
        }

        // nub reads package.json's workspaces when pnpm-workspace.yaml is absent.
        assert_eq!(
            JsPackageManager::nub(LockfileFormat::Pnpm(PnpmVersion::Pnpm9))
                .workspace_source()
                .configured_globs(root, &repo_files)
                .unwrap(),
            Some(vec!["npm/*".to_string()])
        );
    }
    #[test]
    fn derives_the_shared_policy_from_family_and_lockfile_format() {
        struct Policy {
            manager: JsPackageManager,
            name: &'static str,
            command: &'static str,
            exclusions: &'static [&'static str],
            arg_separator: (Option<&'static str>, Option<&'static str>),
            workspace: &'static str,
            lockfile: &'static str,
            pnpm: bool,
            requires_dev_workspaces: bool,
        }

        let cases = [
            Policy {
                manager: JsPackageManager::npm(),
                name: "npm",
                command: "npm",
                exclusions: &["**/node_modules/**"],
                arg_separator: (Some("--"), Some("--")),
                workspace: "package.json",
                lockfile: "package-lock.json",
                pnpm: false,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::yarn(),
                name: "yarn",
                command: "yarn",
                exclusions: &[],
                arg_separator: (None, Some("--")),
                workspace: "package.json",
                lockfile: "yarn.lock",
                pnpm: false,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::berry(),
                name: "berry",
                command: "yarn",
                exclusions: &["**/node_modules", "**/.git", "**/.yarn"],
                arg_separator: (None, None),
                workspace: "package.json",
                lockfile: "yarn.lock",
                pnpm: false,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::pnpm(),
                name: "pnpm",
                command: "pnpm",
                exclusions: &["**/node_modules/**", "**/bower_components/**"],
                arg_separator: (None, None),
                workspace: "pnpm-workspace.yaml",
                lockfile: "pnpm-lock.yaml",
                pnpm: true,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::pnpm6(),
                name: "pnpm6",
                command: "pnpm",
                exclusions: &["**/node_modules/**", "**/bower_components/**"],
                arg_separator: (Some("--"), Some("--")),
                workspace: "pnpm-workspace.yaml",
                lockfile: "pnpm-lock.yaml",
                pnpm: true,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::pnpm9(),
                name: "pnpm9",
                command: "pnpm",
                exclusions: &["**/node_modules/**", "**/bower_components/**"],
                arg_separator: (None, None),
                workspace: "pnpm-workspace.yaml",
                lockfile: "pnpm-lock.yaml",
                pnpm: true,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::bun(),
                name: "bun",
                command: "bun",
                exclusions: &["**/node_modules", "**/.git"],
                arg_separator: (None, Some("--")),
                workspace: "package.json",
                lockfile: "bun.lock",
                pnpm: false,
                requires_dev_workspaces: true,
            },
            Policy {
                manager: JsPackageManager::vlt(),
                name: "vlt",
                command: "vlt",
                exclusions: &["**/node_modules/**"],
                arg_separator: (Some("--"), Some("--")),
                workspace: "vlt.json",
                lockfile: "vlt-lock.json",
                pnpm: false,
                requires_dev_workspaces: true,
            },
            Policy {
                manager: JsPackageManager::nub(LockfileFormat::Npm),
                name: "nub",
                command: "nub",
                exclusions: &["**/node_modules/**"],
                arg_separator: (None, None),
                workspace: "package.json",
                lockfile: "package-lock.json",
                pnpm: false,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::nub(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
                name: "nub",
                command: "nub",
                exclusions: &["**/node_modules/**"],
                arg_separator: (None, None),
                workspace: "pnpm-workspace.yaml",
                lockfile: "pnpm-lock.yaml",
                pnpm: true,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::aube(LockfileFormat::Npm),
                name: "aube",
                command: "aube",
                exclusions: &["**/node_modules/**"],
                arg_separator: (None, None),
                workspace: "aube-workspace.yaml",
                lockfile: "package-lock.json",
                pnpm: false,
                requires_dev_workspaces: false,
            },
            Policy {
                manager: JsPackageManager::aube(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
                name: "aube",
                command: "aube",
                exclusions: &["**/node_modules/**"],
                arg_separator: (None, None),
                workspace: "aube-workspace.yaml",
                lockfile: "pnpm-lock.yaml",
                pnpm: true,
                requires_dev_workspaces: false,
            },
        ];

        let no_args: [&str; 0] = [];
        let dash = ["--"];
        for case in cases {
            let manager = case.manager;
            assert_eq!(manager.name(), case.name, "{manager:?}");
            assert_eq!(manager.variant().as_str(), case.name, "{manager:?}");
            assert_eq!(manager.command(), case.command, "{manager:?}");
            assert_eq!(
                manager.get_default_exclusions().collect::<Vec<_>>(),
                case.exclusions
                    .iter()
                    .map(|exclusion| exclusion.to_string())
                    .collect::<Vec<_>>(),
                "{manager:?}"
            );
            assert_eq!(
                manager.arg_separator(&no_args),
                case.arg_separator.0,
                "{manager:?}"
            );
            assert_eq!(
                manager.arg_separator(&dash),
                case.arg_separator.1,
                "{manager:?}"
            );
            assert_eq!(
                manager.workspace_source().path(),
                case.workspace,
                "{manager:?}"
            );
            assert_eq!(manager.lockfile_name(), case.lockfile, "{manager:?}");
            assert_eq!(manager.is_pnpm_family(), case.pnpm, "{manager:?}");
            assert_eq!(
                manager.requires_dev_workspaces_on_install(),
                case.requires_dev_workspaces,
                "{manager:?}"
            );
        }
    }
}
