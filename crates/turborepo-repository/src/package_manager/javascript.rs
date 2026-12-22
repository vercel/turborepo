//! The JavaScript package manager, composed from the questions it answers.
//!
//! [`PackageManager`] is one enum that answers 3 questions: which binary to
//! run, which lockfile format to parse, and where the workspaces are listed.
//! [`JsPackageManager`] holds one value per question so that code needing one
//! answer stops matching on the enum. The conversion is what the enum already
//! decides on its own; reading and parsing move onto the fields next.

use turborepo_package_manager::Family;

use super::{
    PackageManager, bun, npm,
    pnpm::{self, PnpmVersion},
    vlt, yarn,
};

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
}

/// The file that lists the repository's workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSource {
    /// The root `package.json`, whose `workspaces` field lists them.
    PackageJson,
    /// A file in the repository root dedicated to listing them.
    File(&'static str),
}

impl WorkspaceSource {
    /// The path of the file, relative to the repository root.
    pub fn path(self) -> &'static str {
        match self {
            WorkspaceSource::PackageJson => "package.json",
            WorkspaceSource::File(path) => path,
        }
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
}

impl From<&PackageManager> for JsPackageManager {
    fn from(manager: &PackageManager) -> Self {
        Self {
            family: family(manager),
            lockfile_format: lockfile_format(manager),
            workspace_source: manager
                .workspace_configuration_path()
                .map_or(WorkspaceSource::PackageJson, WorkspaceSource::File),
        }
    }
}

fn family(manager: &PackageManager) -> Family {
    match manager {
        PackageManager::Aube { .. } => Family::Aube,
        PackageManager::Berry | PackageManager::Yarn => Family::Yarn,
        PackageManager::Bun => Family::Bun,
        PackageManager::Npm => Family::Npm,
        PackageManager::Nub { .. } => Family::Nub,
        PackageManager::Pnpm | PackageManager::Pnpm6 | PackageManager::Pnpm9 => Family::Pnpm,
        PackageManager::Vlt => Family::Vlt,
    }
}

/// A manager without a lockfile of its own takes the format of the manager it
/// delegates to.
fn lockfile_format(manager: &PackageManager) -> LockfileFormat {
    match manager {
        PackageManager::Pnpm6 => LockfileFormat::Pnpm(PnpmVersion::Pnpm6),
        PackageManager::Pnpm => LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8),
        PackageManager::Pnpm9 => LockfileFormat::Pnpm(PnpmVersion::Pnpm9),
        PackageManager::Npm => LockfileFormat::Npm,
        PackageManager::Yarn => LockfileFormat::Yarn,
        PackageManager::Berry => LockfileFormat::Berry,
        PackageManager::Bun => LockfileFormat::Bun,
        PackageManager::Vlt => LockfileFormat::Vlt,
        PackageManager::Nub { lockfile } | PackageManager::Aube { lockfile } => {
            lockfile_format(lockfile)
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use test_case::test_case;

    use super::*;

    #[test_case(PackageManager::Berry, "yarn", "yarn.lock", "package.json"; "berry")]
    #[test_case(PackageManager::Npm, "npm", "package-lock.json", "package.json"; "npm")]
    #[test_case(PackageManager::Pnpm9, "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm9")]
    #[test_case(PackageManager::Pnpm, "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm")]
    #[test_case(PackageManager::Pnpm6, "pnpm", "pnpm-lock.yaml", "pnpm-workspace.yaml"; "pnpm6")]
    #[test_case(PackageManager::Yarn, "yarn", "yarn.lock", "package.json"; "yarn")]
    #[test_case(PackageManager::Bun, "bun", "bun.lock", "package.json"; "bun")]
    #[test_case(PackageManager::Vlt, "vlt", "vlt-lock.json", "vlt.json"; "vlt")]
    #[test_case(
        PackageManager::Nub { lockfile: Box::new(PackageManager::Pnpm9) },
        "nub",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml";
        "nub over pnpm"
    )]
    #[test_case(
        PackageManager::Nub { lockfile: Box::new(PackageManager::Npm) },
        "nub",
        "package-lock.json",
        "package.json";
        "nub over npm"
    )]
    #[test_case(
        PackageManager::Aube { lockfile: Box::new(PackageManager::Pnpm9) },
        "aube",
        "pnpm-lock.yaml",
        "aube-workspace.yaml";
        "aube over pnpm"
    )]
    #[test_case(
        PackageManager::Aube { lockfile: Box::new(PackageManager::Npm) },
        "aube",
        "package-lock.json",
        "aube-workspace.yaml";
        "aube over npm"
    )]
    fn names_the_binary_the_lockfile_and_the_workspace_source(
        manager: PackageManager,
        family: &str,
        lockfile: &str,
        workspaces: &str,
    ) {
        let js = JsPackageManager::from(&manager);

        assert_eq!(js.family().name(), family);
        assert_eq!(js.family().name(), manager.command());
        assert_eq!(js.lockfile_format().lockfile_name(), lockfile);
        assert_eq!(
            js.lockfile_format().lockfile_name(),
            manager.lockfile_name()
        );
        assert_eq!(js.workspace_source().path(), workspaces);
        assert_eq!(
            js.workspace_source().path(),
            manager
                .workspace_configuration_path()
                .unwrap_or("package.json")
        );
    }

    #[test]
    fn keeps_the_pnpm_major_each_variant_encodes() {
        for (manager, version) in [
            (PackageManager::Pnpm6, PnpmVersion::Pnpm6),
            (PackageManager::Pnpm, PnpmVersion::Pnpm7And8),
            (PackageManager::Pnpm9, PnpmVersion::Pnpm9),
        ] {
            let js = JsPackageManager::from(&manager);
            assert_eq!(js.lockfile_format(), LockfileFormat::Pnpm(version));
            assert_eq!(PnpmVersion::try_from(&manager).ok(), Some(version));
        }
    }
}
