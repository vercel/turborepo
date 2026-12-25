//! The repository description shared with TypeScript tools.
//!
//! One Rust value owns the repository facts that `@turbo/utils` exposes
//! through `describeRepo`. Its TypeScript type is generated from these
//! declarations into `@turbo/utils`.

use serde::Serialize;
use ts_rs::TS;
use turbopath::{AbsoluteSystemPath, PathError};

use crate::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback, ResolvedJavaScript},
    package_json::{self, PackageJson},
    package_manager::{self, Family, JsPackageManager, PackageManagerVariant, RegistryCommand},
    repo_files::RepoFiles,
    workspaces::{self, WorkspaceGlobs},
};

/// A repository could not be described from its files.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    PackageManager(#[from] package_manager::Error),
    #[error(transparent)]
    PackageJson(#[from] package_json::Error),
    #[error(transparent)]
    Workspaces(#[from] workspaces::Error),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("Unable to describe repository workspaces: {0}")]
    WorkspaceGlobs(String),
}

/// The facts TypeScript tools need about one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "../../../packages/turbo-utils/src/generated/repo-description.ts")]
pub struct RepoDescription {
    /// Absolute path to the repository root.
    pub root: String,
    /// The resolved JavaScript package manager.
    pub package_manager: RepoPackageManager,
    /// Workspace globs that say where packages live.
    pub globs: Vec<String>,
    /// Workspace packages, sorted by path relative to the repository root.
    pub packages: Vec<RepoPackage>,
}

/// The package manager facts in a [`RepoDescription`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "../../../packages/turbo-utils/src/generated/repo-description.ts")]
pub struct RepoPackageManager {
    /// Canonical package manager name, such as `pnpm`.
    pub name: Family,
    /// Resolved variant, such as `pnpm9` or `berry`.
    pub variant: PackageManagerVariant,
    /// Version from the root `package.json` declaration, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub declared_version: Option<String>,
    /// Lockfile file name relative to the repository root.
    pub lockfile: String,
    /// The command that runs a package from the registry.
    pub registry_command: RegistryCommand,
}

impl RepoPackageManager {
    /// Derive every package manager fact from one resolved package manager.
    pub fn new(package_manager: &JsPackageManager, declared_version: Option<&str>) -> Self {
        Self {
            name: package_manager.family(),
            variant: package_manager.variant(),
            declared_version: declared_version.map(str::to_owned),
            lockfile: package_manager.lockfile_name().to_owned(),
            registry_command: package_manager.registry_command(),
        }
    }
}

/// One workspace package in a [`RepoDescription`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "../../../packages/turbo-utils/src/generated/repo-description.ts")]
pub struct RepoPackage {
    /// Package name from its manifest.
    pub name: String,
    /// Package directory relative to the repository root, with `/` separators.
    pub path: String,
}

impl RepoDescription {
    /// Describe a repository through the same workspace resolution used by
    /// repository commands.
    pub fn from_root(
        repo_root: &AbsoluteSystemPath,
        package_json: &PackageJson,
        repo_files: &RepoFiles,
        fallback: PackageManagerFallback,
    ) -> Result<Self, Error> {
        let resolved = JavaScriptWorkspace::resolve(repo_root, package_json, repo_files, fallback)?;
        Self::from_resolved(repo_root, &resolved)
    }

    /// Describe a repository from one resolved JavaScript workspace.
    pub fn from_resolved(
        repo_root: &AbsoluteSystemPath,
        resolved: &ResolvedJavaScript,
    ) -> Result<Self, Error> {
        let package_manager = resolved.package_manager();
        let (globs, packages) = match resolved.globs() {
            Ok(workspace_globs) => (
                resolved.configured_globs().unwrap_or_default().to_vec(),
                packages_for_workspace_globs(repo_root, workspace_globs)?,
            ),
            Err(error) if matches!(error.as_ref(), package_manager::Error::Workspace(_)) => {
                (Vec::new(), Vec::new())
            }
            Err(error) => return Err(Error::WorkspaceGlobs(error.to_string())),
        };

        Ok(Self {
            root: repo_root.to_string(),
            package_manager: RepoPackageManager::new(package_manager, resolved.declared_version()),
            globs,
            packages,
        })
    }
}

fn packages_for_workspace_globs(
    repo_root: &AbsoluteSystemPath,
    globs: &WorkspaceGlobs,
) -> Result<Vec<RepoPackage>, Error> {
    let mut packages = Vec::new();
    for manifest_path in globs.get_package_jsons(repo_root)? {
        let Some(directory) = manifest_path.parent() else {
            continue;
        };
        let package_json = PackageJson::load(&manifest_path)?;
        let name = package_json
            .name
            .as_deref()
            .map(String::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| directory.file_name().unwrap_or_default().to_owned());
        packages.push(RepoPackage {
            name,
            path: repo_root.anchor(directory)?.to_unix().to_string(),
        });
    }
    packages.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::package_manager::{LockfileFormat, pnpm::PnpmVersion};

    const FIXTURE: &str = include_str!("../tests/fixtures/repo-description/example.json");

    #[test]
    fn package_manager_description_derives_from_resolved_manager() {
        let cases = [
            (
                JsPackageManager::npm(),
                Family::Npm,
                PackageManagerVariant::Npm,
                "package-lock.json",
                "npx",
                &["--yes"][..],
            ),
            (
                JsPackageManager::yarn(),
                Family::Yarn,
                PackageManagerVariant::Yarn,
                "yarn.lock",
                "npx",
                &["--yes"][..],
            ),
            (
                JsPackageManager::berry(),
                Family::Yarn,
                PackageManagerVariant::Berry,
                "yarn.lock",
                "yarn",
                &["dlx"][..],
            ),
            (
                JsPackageManager::pnpm(),
                Family::Pnpm,
                PackageManagerVariant::Pnpm,
                "pnpm-lock.yaml",
                "pnpm",
                &["dlx"][..],
            ),
            (
                JsPackageManager::pnpm6(),
                Family::Pnpm,
                PackageManagerVariant::Pnpm6,
                "pnpm-lock.yaml",
                "pnpm",
                &["dlx"][..],
            ),
            (
                JsPackageManager::pnpm9(),
                Family::Pnpm,
                PackageManagerVariant::Pnpm9,
                "pnpm-lock.yaml",
                "pnpm",
                &["dlx"][..],
            ),
            (
                JsPackageManager::bun(),
                Family::Bun,
                PackageManagerVariant::Bun,
                "bun.lock",
                "bun",
                &["x"][..],
            ),
            (
                JsPackageManager::vlt(),
                Family::Vlt,
                PackageManagerVariant::Vlt,
                "vlt-lock.json",
                "vlx",
                &["--yes", "--"][..],
            ),
            (
                JsPackageManager::nub(LockfileFormat::Npm),
                Family::Nub,
                PackageManagerVariant::Nub,
                "package-lock.json",
                "nubx",
                &[][..],
            ),
            (
                JsPackageManager::nub(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
                Family::Nub,
                PackageManagerVariant::Nub,
                "pnpm-lock.yaml",
                "nubx",
                &[][..],
            ),
            (
                JsPackageManager::aube(LockfileFormat::Npm),
                Family::Aube,
                PackageManagerVariant::Aube,
                "package-lock.json",
                "aubx",
                &[][..],
            ),
            (
                JsPackageManager::aube(LockfileFormat::Pnpm(PnpmVersion::Pnpm9)),
                Family::Aube,
                PackageManagerVariant::Aube,
                "pnpm-lock.yaml",
                "aubx",
                &[][..],
            ),
        ];

        for (manager, name, variant, lockfile, executable, args) in cases {
            let description = RepoPackageManager::new(&manager, Some("1.2.3"));
            assert_eq!(description.name, name, "{manager:?}");
            assert_eq!(description.variant, variant, "{manager:?}");
            assert_eq!(description.declared_version.as_deref(), Some("1.2.3"));
            assert_eq!(description.lockfile, lockfile, "{manager:?}");
            assert_eq!(
                description.registry_command,
                RegistryCommand { executable, args },
                "{manager:?}"
            );
            assert_eq!(
                description.registry_command.command_line("pkg"),
                [executable]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain(["pkg"])
                    .collect::<Vec<_>>()
                    .join(" "),
                "{manager:?}"
            );
        }
    }

    #[test]
    fn generated_typescript_matches_the_rust_declarations() {
        use ts_rs::TS;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/turbo-utils/src/generated/repo-description.ts");
        let generated = std::fs::read_to_string(&path).unwrap();
        for (kind, declaration, docs) in [
            (
                "RepoDescription",
                RepoDescription::decl(),
                RepoDescription::docs(),
            ),
            (
                "RepoPackageManager",
                RepoPackageManager::decl(),
                RepoPackageManager::docs(),
            ),
            ("RepoPackage", RepoPackage::decl(), RepoPackage::docs()),
            (
                "RegistryCommand",
                RegistryCommand::decl(),
                RegistryCommand::docs(),
            ),
            (
                "PackageManagerVariant",
                PackageManagerVariant::decl(),
                PackageManagerVariant::docs(),
            ),
            ("PackageManagerFamily", Family::decl(), Family::docs()),
        ] {
            assert!(
                generated.contains(&format!("export {declaration}")),
                "generated TypeScript is missing {kind}"
            );
            if let Some(docs) = docs {
                assert!(
                    generated.contains(&docs),
                    "generated TypeScript is missing the docs for {kind}"
                );
            }
        }
    }

    #[test]
    #[ignore = "regenerates the committed TypeScript file; run with --ignored"]
    fn export_bindings_repodescription() {
        use ts_rs::TS;

        RepoDescription::export_all().expect("could not export RepoDescription");
    }

    #[test]
    fn serializes_the_consumer_fixture() {
        let description = RepoDescription {
            root: "/repo".to_string(),
            package_manager: RepoPackageManager::new(&JsPackageManager::pnpm9(), Some("9.12.3")),
            globs: vec!["packages/*".to_string()],
            packages: vec![
                RepoPackage {
                    name: "app".to_string(),
                    path: "packages/app".to_string(),
                },
                RepoPackage {
                    name: "ui".to_string(),
                    path: "packages/ui".to_string(),
                },
            ],
        };
        let expected: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(serde_json::to_value(&description).unwrap(), expected);
    }

    #[test]
    fn omits_declared_version_when_the_declaration_has_none() {
        let description = RepoPackageManager::new(&JsPackageManager::npm(), None);
        assert_eq!(
            serde_json::to_value(&description).unwrap(),
            json!({
                "name": "npm",
                "variant": "npm",
                "lockfile": "package-lock.json",
                "registryCommand": {
                    "executable": "npx",
                    "args": ["--yes"]
                }
            })
        );
    }

    fn write_repository_file(root: &AbsoluteSystemPath, relative: &str, contents: &str) {
        let path = root.join_components(&relative.split('/').collect::<Vec<_>>());
        if let Some(parent) = path.parent() {
            parent.create_dir_all().unwrap();
        }
        path.create_with_contents(contents).unwrap();
    }

    #[test]
    fn describes_a_repository_from_disk() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        write_repository_file(
            root,
            "package.json",
            r#"{"name":"root","packageManager":"pnpm@9.12.3"}"#,
        );
        write_repository_file(
            root,
            "pnpm-workspace.yaml",
            "packages:\n  - \"packages/*\"\n  - \"!packages/excluded\"\n",
        );
        write_repository_file(root, "packages/ui/package.json", r#"{"name":"ui"}"#);
        write_repository_file(root, "packages/app/package.json", r#"{"name":"app"}"#);
        write_repository_file(
            root,
            "packages/excluded/package.json",
            r#"{"name":"excluded"}"#,
        );
        write_repository_file(root, "packages/unnamed/package.json", r#"{}"#);

        let package_json = PackageJson::load(&root.join_component("package.json")).unwrap();
        let description = RepoDescription::from_root(
            root,
            &package_json,
            &RepoFiles::new(),
            PackageManagerFallback::DetectOrNpm,
        )
        .unwrap();

        assert_eq!(description.root, root.to_string());
        assert_eq!(description.package_manager.name, Family::Pnpm);
        assert_eq!(
            description.package_manager.variant,
            PackageManagerVariant::Pnpm9
        );
        assert_eq!(
            description.package_manager.declared_version.as_deref(),
            Some("9.12.3")
        );
        assert_eq!(description.globs, vec!["packages/*", "!packages/excluded"]);
        assert_eq!(
            description.packages,
            vec![
                RepoPackage {
                    name: "app".to_string(),
                    path: "packages/app".to_string(),
                },
                RepoPackage {
                    name: "ui".to_string(),
                    path: "packages/ui".to_string(),
                },
                RepoPackage {
                    name: "unnamed".to_string(),
                    path: "packages/unnamed".to_string(),
                },
            ]
        );
    }

    #[test]
    fn describes_a_repository_without_workspaces_as_empty() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        write_repository_file(
            root,
            "package.json",
            r#"{"name":"root","packageManager":"npm@10.9.0"}"#,
        );

        let package_json = PackageJson::load(&root.join_component("package.json")).unwrap();
        let description = RepoDescription::from_root(
            root,
            &package_json,
            &RepoFiles::new(),
            PackageManagerFallback::DetectOrNpm,
        )
        .unwrap();

        assert_eq!(description.package_manager.name, Family::Npm);
        assert!(description.globs.is_empty());
        assert!(description.packages.is_empty());
    }
}
