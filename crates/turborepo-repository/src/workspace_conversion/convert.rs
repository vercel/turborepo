use serde::Serialize;
use turborepo_package_manager::Family;

use super::{
    ConversionError, ConversionErrorKind, ConversionEvent, ConversionEventKind, ConversionOptions,
    ConvertTarget, OperationOutput, Project, clean, create, remove,
};

/// The install command a host runs for a target package manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallMeta {
    pub name: String,
    pub template: String,
    pub command: String,
    pub install_args: Vec<String>,
    pub version: String,
    pub executable: String,
    pub semver: String,
    pub is_default: bool,
}

fn install_metas(family: Family) -> Vec<InstallMeta> {
    let meta = |name: &str,
                template: &str,
                command: &str,
                install_args: &[&str],
                version: &str,
                executable: &str,
                semver: &str,
                is_default: bool| InstallMeta {
        name: name.to_string(),
        template: template.to_string(),
        command: command.to_string(),
        install_args: install_args.iter().map(|arg| (*arg).to_string()).collect(),
        version: version.to_string(),
        executable: executable.to_string(),
        semver: semver.to_string(),
        is_default,
    };
    match family {
        Family::Npm => vec![meta(
            "npm",
            "npm",
            "npm",
            &["install"],
            "latest",
            "npx",
            "*",
            true,
        )],
        Family::Pnpm => vec![
            meta(
                "pnpm6",
                "pnpm",
                "pnpm",
                &["install"],
                "latest-6",
                "pnpx",
                "6.x",
                false,
            ),
            meta(
                "pnpm",
                "pnpm",
                "pnpm",
                &["install", "--fix-lockfile"],
                "latest",
                "pnpm dlx",
                ">=7",
                true,
            ),
        ],
        Family::Yarn => vec![
            meta(
                "yarn",
                "yarn",
                "yarn",
                &["install"],
                "1.x",
                "npx",
                "<2",
                true,
            ),
            meta(
                "berry",
                "berry",
                "yarn",
                &["install", "--no-immutable"],
                "stable",
                "yarn dlx",
                ">=2",
                false,
            ),
        ],
        Family::Bun => vec![meta(
            "bun",
            "bun",
            "bun",
            &["install"],
            "latest",
            "bunx",
            "^1.0.1",
            true,
        )],
        Family::Vlt => vec![meta(
            "vlt",
            "vlt",
            "vlt",
            &["install"],
            "latest",
            "vlx",
            ">=1.9.0",
            true,
        )],
        Family::Nub => vec![meta(
            "nub",
            "nub",
            "nub",
            &["install"],
            "latest",
            "nub exec",
            "*",
            true,
        )],
        Family::Aube => vec![meta(
            "aube",
            "aube",
            "aube",
            &["install"],
            "latest",
            "aube",
            "*",
            true,
        )],
    }
}

/// Every install recipe, grouped by family for compatibility with the
/// JavaScript package's exported table.
pub fn all_install_metas() -> Vec<(String, Vec<InstallMeta>)> {
    Family::ALL
        .into_iter()
        .map(|family| (family.name().to_string(), install_metas(family)))
        .collect()
}

/// Resolve the install recipe for a target version, or `None` when the
/// version is unsupported or is not a parseable semantic version.
pub fn install_meta(family: Family, version: Option<&str>) -> Option<InstallMeta> {
    let metas = install_metas(family);
    match version {
        None => metas.into_iter().find(|meta| meta.is_default),
        Some(version) => {
            let parsed = node_semver::Version::parse(version.trim()).ok()?;
            metas.into_iter().find(|meta| {
                node_semver::Range::parse(meta.semver.as_str())
                    .is_ok_and(|range| range.satisfies(&parsed))
            })
        }
    }
}

/// Validate and perform the pre-install conversion steps: remove the old
/// manager's metadata when requested and create the target's metadata.
pub fn convert_start(
    project: &Project,
    target: &ConvertTarget,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    if !options.ignore_unchanged_package_manager {
        if project.package_manager == target.family {
            return Err(ConversionError::new(
                ConversionErrorKind::PackageManagerAlreadyInUse,
                "You are already using this package manager",
            ));
        }
        if target.version.as_deref().is_none_or(str::is_empty) {
            return Err(ConversionError::new(
                ConversionErrorKind::PackageManagerCouldNotBeFound,
                format!(
                    "{} is not installed, or could not be located",
                    target.family.name()
                ),
            ));
        }
    }

    let mut events = Vec::new();
    if !options.ignore_unchanged_package_manager {
        let removed = remove(project, project.package_manager, options)?;
        events.extend(removed.events);
    }
    let created = create(project, target.family, target.version.as_deref(), options)?;
    events.extend(created.events);
    Ok(OperationOutput::events(events))
}

/// Clean up the old package manager's remaining metadata after installation.
pub fn convert_finish(
    project: &Project,
    target: &ConvertTarget,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    let mut events = vec![ConversionEvent::new(
        ConversionEventKind::MainStep,
        format!("Cleaning up {} workspaces", project.package_manager.name()),
    )];
    if project.package_manager != target.family {
        let cleaned = clean(project, options)?;
        events.extend(cleaned.events);
    }
    Ok(OperationOutput::events(events))
}
