//! The repository description shared with TypeScript tools.
//!
//! One Rust value owns the repository facts that `@turbo/utils` exposes
//! through `describeRepo`. Its TypeScript type is generated from these
//! declarations into `@turbo/utils`.

use serde::Serialize;
use ts_rs::TS;

use crate::package_manager::{Family, JsPackageManager, PackageManagerVariant, RegistryCommand};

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
}
