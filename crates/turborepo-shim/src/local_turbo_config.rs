#![allow(clippy::disallowed_methods)]

use std::env;

use tracing::debug;
use turborepo_ecosystems::inference::RepoState;
use turborepo_repository::{package_manager::JsPackageManager, repo_files::RepoFiles};

const TURBO_DOWNLOAD_LOCAL_ENABLED: &str = "TURBO_DOWNLOAD_LOCAL_ENABLED";

/// Struct containing information about the desired local turbo version
/// according to lockfiles, package.jsons, and if all else fails turbo.json
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalTurboConfig {
    turbo_version: String,
}

fn is_env_var_truthy(env_var: &str) -> Option<bool> {
    let value = env::var(env_var).ok()?;
    match value.as_str() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

impl LocalTurboConfig {
    pub(crate) fn infer(repo_state: &RepoState) -> Option<Self> {
        Self::infer_internal(repo_state, is_env_var_truthy(TURBO_DOWNLOAD_LOCAL_ENABLED))
    }

    // Used for testing when we want to manually set the controlling env var
    fn infer_internal(repo_state: &RepoState, is_enabled: Option<bool>) -> Option<Self> {
        // TODO: once we have properly communicated this functionality we should make
        // this opt-out.
        if !is_enabled.unwrap_or(false) {
            debug!("downloading correct local version not enabled");
            return None;
        }
        let turbo_version = Self::turbo_version_from_lockfile(repo_state)?;
        Some(Self { turbo_version })
    }

    pub(crate) fn turbo_version(&self) -> &str {
        &self.turbo_version
    }

    fn turbo_version_from_lockfile(repo_state: &RepoState) -> Option<String> {
        let javascript = repo_state.javascript.as_ref()?;
        let repo_files = RepoFiles::new();
        if let Ok(package_manager) = &javascript.package_manager {
            let lockfile = package_manager
                .read_lockfile(&repo_state.root, &javascript.package_json, &repo_files)
                .ok()?;
            return lockfile.turbo_version();
        }

        // If there isn't a package manager, just try to parse all known lockfiles
        // This isn't the most efficient, but since we'll be hitting network to download
        // the correct binary the unnecessary file reads aren't costly relative to the
        // download.
        JsPackageManager::supported_managers()
            .iter()
            .find_map(|pm| {
                let lockfile = pm
                    .read_lockfile(&repo_state.root, &javascript.package_json, &repo_files)
                    .ok()?;
                lockfile.turbo_version()
            })
    }
}

#[cfg(test)]
mod test {
    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPath;
    use turborepo_ecosystems::inference::{JavaScriptRoot, RepoMode};
    use turborepo_repository::{package_json::PackageJson, package_manager::Error};

    use super::*;

    #[test]
    fn test_package_manager_and_lockfile() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson::default(),
                package_manager: Ok(JsPackageManager::npm()),
            }),
        };
        let lockfile = root.join_component("package-lock.json");
        lockfile.create_with_contents(include_bytes!(
            "../fixtures/local_config/turbov2.package-lock.json"
        ))?;

        assert_eq!(
            LocalTurboConfig::infer_internal(&repo, Some(true)),
            Some(LocalTurboConfig {
                turbo_version: "2.0.3".into()
            })
        );
        Ok(())
    }

    #[test]
    fn test_just_lockfile() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson::default(),
                package_manager: Err(Error::MissingPackageManager),
            }),
        };
        let lockfile = root.join_component("package-lock.json");
        lockfile.create_with_contents(include_bytes!(
            "../fixtures/local_config/turbov2.package-lock.json"
        ))?;

        assert_eq!(
            LocalTurboConfig::infer_internal(&repo, Some(true)),
            Some(LocalTurboConfig {
                turbo_version: "2.0.3".into()
            })
        );
        Ok(())
    }

    #[test]
    fn test_package_json_dep() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson {
                    dependencies: Some(
                        vec![("turbo".into(), "^2.0.0".into())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
                package_manager: Err(Error::MissingPackageManager),
            }),
        };

        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None,);
        Ok(())
    }

    #[test]
    fn test_package_json_dev_dep() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson {
                    dev_dependencies: Some(
                        vec![("turbo".into(), "^2.0.0".into())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
                package_manager: Err(Error::MissingPackageManager),
            }),
        };

        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None);
        Ok(())
    }

    #[test]
    fn test_v1_schema() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson::default(),
                package_manager: Err(Error::MissingPackageManager),
            }),
        };
        let turbo_json = root.join_component("turbo.json");
        turbo_json
            .create_with_contents(include_bytes!("../fixtures/local_config/turbo.v1.json"))?;
        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None);
        Ok(())
    }

    #[test]
    fn test_v2_schema() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson::default(),
                package_manager: Err(Error::MissingPackageManager),
            }),
        };
        let turbo_json = root.join_component("turbo.json");
        turbo_json
            .create_with_contents(include_bytes!("../fixtures/local_config/turbo.v2.json"))?;
        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None,);
        Ok(())
    }

    #[test]
    fn native_root_does_not_resolve_a_javascript_lockfile() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: None,
        };
        root.join_component("package-lock.json")
            .create_with_contents(include_bytes!(
                "../fixtures/local_config/turbov2.package-lock.json"
            ))?;

        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None);
        Ok(())
    }

    #[test]
    fn nothing() -> Result<(), Box<dyn std::error::Error>> {
        let tmpdir = TempDir::with_prefix("local_config")?;
        let root = AbsoluteSystemPath::from_std_path(tmpdir.path())?;
        let repo = RepoState {
            root: root.to_owned(),
            mode: RepoMode::MultiPackage,
            javascript: Some(JavaScriptRoot {
                package_json: PackageJson::default(),
                package_manager: Err(Error::MissingPackageManager),
            }),
        };
        assert_eq!(LocalTurboConfig::infer_internal(&repo, Some(true)), None,);
        Ok(())
    }
}
