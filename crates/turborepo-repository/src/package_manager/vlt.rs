use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::ErrorKind,
};

use serde::Deserialize;
use tracing::debug;
use turbopath::AbsoluteSystemPath;

use crate::package_manager::{Error, PackageManager, pnpm, pnpm::PnpmCatalogs};

pub const LOCKFILE: &str = "vlt-lock.json";
/// vlt's project configuration. Besides `workspaces` it holds settings an
/// install depends on, such as registries, catalogs and graph modifiers.
pub const WORKSPACE_CONFIGURATION_PATH: &str = "vlt.json";

pub struct VltDetector<'a> {
    repo_root: &'a AbsoluteSystemPath,
    found: bool,
}

impl<'a> VltDetector<'a> {
    pub fn new(repo_root: &'a AbsoluteSystemPath) -> Self {
        Self {
            repo_root,
            found: false,
        }
    }
}

impl Iterator for VltDetector<'_> {
    type Item = Result<PackageManager, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.found {
            return None;
        }

        self.found = true;
        self.repo_root
            .join_component(LOCKFILE)
            .exists()
            .then_some(Ok(PackageManager::Vlt))
    }
}

/// The one field read from `vlt.json` and from the root `package.json`. Its
/// shape is checked separately, so a wrong one is reported as such.
#[derive(Debug, Deserialize)]
struct Config {
    workspaces: Option<serde_json::Value>,
}

/// The `workspaces` field of `vlt.json`: a glob, a list of globs, or globs
/// under named groups.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Workspaces {
    Globs(Globs),
    Groups(BTreeMap<String, Globs>),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Globs {
    One(String),
    Many(Vec<String>),
}

impl From<Globs> for Vec<String> {
    fn from(globs: Globs) -> Self {
        match globs {
            Globs::One(glob) => vec![glob],
            Globs::Many(globs) => globs,
        }
    }
}

/// The `workspaces` field of a root `package.json`, in the shapes vlt takes
/// from it: a glob, a list of globs, or yarn's `{ packages, nohoist }`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ManifestWorkspaces {
    Globs(Globs),
    Yarn(YarnWorkspaces),
}

// Any other key would be a named group, which vlt only takes from `vlt.json`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YarnWorkspaces {
    packages: Option<Globs>,
    // parsed and ignored, so a yarn 1 project stays valid
    #[serde(rename = "nohoist")]
    _nohoist: Option<serde_json::Value>,
}

/// Workspace globs and the file that declared them.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfiguredWorkspaces {
    pub globs: Vec<String>,
    /// `vlt.json`, `package.json` or `pnpm-workspace.yaml`
    pub source: &'static str,
}

fn read(repo_root: &AbsoluteSystemPath, file: &str) -> Result<Option<String>, Error> {
    match fs::read_to_string(repo_root.join_component(file)) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn invalid(file: &str, reason: impl std::fmt::Display) -> Error {
    Error::Other(anyhow::anyhow!("{file}: {reason}"))
}

/// Workspaces the way vlt resolves them: the `workspaces` field of `vlt.json`
/// wins whenever it is set, then comes the one of the root `package.json`,
/// then the `packages` of a `pnpm-workspace.yaml`. The order is keyed on the
/// field, a `vlt.json` that says nothing about workspaces falls through.
///
/// Returns `None` if none of them declares any workspaces. A file vlt would
/// refuse to read is an error here as well, instead of a project that
/// quietly has no packages.
///
/// One difference remains: named groups are merged into a single list, so a
/// `!` pattern excludes from every group, where vlt applies it to its own
/// group only.
pub fn get_configured_workspaces(
    repo_root: &AbsoluteSystemPath,
) -> Result<Option<ConfiguredWorkspaces>, Error> {
    let workspaces = |file: &'static str| -> Result<Option<serde_json::Value>, Error> {
        let Some(contents) = read(repo_root, file)? else {
            return Ok(None);
        };
        let config: Config =
            serde_json::from_str(&contents).map_err(|error| invalid(file, error))?;
        Ok(config.workspaces)
    };

    let file = WORKSPACE_CONFIGURATION_PATH;
    if let Some(workspaces) = workspaces(file)? {
        let globs = match serde_json::from_value(workspaces) {
            Ok(Workspaces::Globs(globs)) => globs.into(),
            Ok(Workspaces::Groups(groups)) => groups.into_values().flat_map(Vec::from).collect(),
            Err(_) => {
                return Err(invalid(
                    file,
                    "`workspaces` must be a glob, a list of globs, or named groups of them",
                ));
            }
        };
        return Ok(Some(ConfiguredWorkspaces {
            globs,
            source: file,
        }));
    }

    let file = "package.json";
    if let Some(workspaces) = workspaces(file)? {
        let globs = match serde_json::from_value(workspaces) {
            Ok(ManifestWorkspaces::Globs(globs)) => globs.into(),
            Ok(ManifestWorkspaces::Yarn(yarn)) => yarn.packages.map(Vec::from).unwrap_or_default(),
            Err(_) => {
                return Err(invalid(
                    file,
                    "`workspaces` must be a glob, a list of globs, or `{ \"packages\": [...] }`. \
                     Named workspace groups belong in vlt.json",
                ));
            }
        };
        return Ok(Some(ConfiguredWorkspaces {
            globs,
            source: file,
        }));
    }

    Ok(
        pnpm::get_configured_workspace_globs(repo_root).map(|globs| ConfiguredWorkspaces {
            globs,
            source: pnpm::WORKSPACE_CONFIGURATION_PATH,
        }),
    )
}

/// The catalogs of `vlt.json`: `catalog` is what a bare `catalog:` reads,
/// `catalogs` holds the named ones.
#[derive(Debug, Deserialize)]
struct Catalogs {
    #[serde(default)]
    catalog: HashMap<String, String>,
    #[serde(default)]
    catalogs: HashMap<String, HashMap<String, String>>,
}

/// Catalog definitions from `vlt.json`, for telling whether a `catalog:`
/// dependency names a workspace. vlt links one for a catalog entry the same
/// way it does for a range written in the manifest.
///
/// Returns `None` if there are none or the file can't be read (non-fatal:
/// `get_configured_workspaces` is what reports a `vlt.json` vlt would refuse).
pub fn read_catalogs(repo_root: &AbsoluteSystemPath) -> Option<PnpmCatalogs> {
    let file = WORKSPACE_CONFIGURATION_PATH;
    let contents = read(repo_root, file).ok()??;
    let Catalogs {
        catalog,
        mut catalogs,
    } = serde_json::from_str(&contents)
        .inspect_err(|e| debug!("unable to read catalogs of {file}: {e}"))
        .ok()?;
    if catalog.is_empty() && catalogs.is_empty() {
        return None;
    }
    // `PnpmCatalogs` reads `catalog:default` from the default catalog, where
    // vlt reads a catalog named `default`. Both end up in one map, with
    // `catalog` first in line for a name the two define.
    let mut default = catalogs.remove("default").unwrap_or_default();
    default.extend(catalog);
    Some(PnpmCatalogs {
        default,
        named: catalogs,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;
    use test_case::test_case;
    use turbopath::AbsoluteSystemPathBuf;

    use super::*;

    const PNPM_WORKSPACE: &str = "packages:\n  - \"pnpm/*\"\n";

    fn configured(
        vlt_json: Option<&str>,
        package_json: &str,
        pnpm_workspace: Option<&str>,
    ) -> Result<Option<ConfiguredWorkspaces>, Error> {
        let root = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(root.path()).unwrap();
        if let Some(vlt_json) = vlt_json {
            repo_root
                .join_component(WORKSPACE_CONFIGURATION_PATH)
                .create_with_contents(vlt_json)
                .unwrap();
        }
        repo_root
            .join_component("package.json")
            .create_with_contents(package_json)
            .unwrap();
        if let Some(pnpm_workspace) = pnpm_workspace {
            repo_root
                .join_component(pnpm::WORKSPACE_CONFIGURATION_PATH)
                .create_with_contents(pnpm_workspace)
                .unwrap();
        }
        get_configured_workspaces(&repo_root)
    }

    fn workspaces(globs: &[&str], source: &'static str) -> Option<ConfiguredWorkspaces> {
        Some(ConfiguredWorkspaces {
            globs: globs.iter().map(|glob| glob.to_string()).collect(),
            source,
        })
    }

    #[test_case(json!("packages/*"), &["packages/*"]; "glob")]
    #[test_case(json!(["packages/*", "!packages/skip"]), &["packages/*", "!packages/skip"]; "list")]
    #[test_case(json!({"apps": "apps/*", "libs": ["libs/*", "tools/*"]}), &["apps/*", "libs/*", "tools/*"]; "groups")]
    #[test_case(json!([]), &[]; "empty")]
    fn test_vlt_json_workspaces(declared: serde_json::Value, expected: &[&str]) {
        // set in vlt.json, so nothing else is read
        let configured = configured(
            Some(&json!({"workspaces": declared}).to_string()),
            &json!({"workspaces": ["npm/*"]}).to_string(),
            Some(PNPM_WORKSPACE),
        )
        .unwrap();
        assert_eq!(configured, workspaces(expected, "vlt.json"));
    }

    #[test_case(json!(["npm/*"]), &["npm/*"]; "list")]
    #[test_case(json!("npm/*"), &["npm/*"]; "glob")]
    #[test_case(json!({"packages": ["yarn/*"], "nohoist": ["**/react"]}), &["yarn/*"]; "yarn")]
    #[test_case(json!({"nohoist": ["**/react"]}), &[]; "yarn without packages")]
    // declared, so `pnpm-workspace.yaml` is not read
    #[test_case(json!([]), &[]; "empty")]
    fn test_package_json_workspaces(declared: serde_json::Value, expected: &[&str]) {
        for vlt_json in [None, Some(r#"{"config": {}}"#)] {
            let configured = configured(
                vlt_json,
                &json!({"workspaces": declared}).to_string(),
                Some(PNPM_WORKSPACE),
            )
            .unwrap();
            assert_eq!(configured, workspaces(expected, "package.json"));
        }
    }

    #[test]
    fn test_pnpm_workspace_fallback() {
        for vlt_json in [None, Some(r#"{"config": {}}"#)] {
            assert_eq!(
                configured(vlt_json, "{}", Some(PNPM_WORKSPACE)).unwrap(),
                workspaces(&["pnpm/*"], "pnpm-workspace.yaml")
            );
            assert_eq!(configured(vlt_json, "{}", None).unwrap(), None);
        }
    }

    // vlt refuses each of these, a project without packages would hide it
    #[test_case(Some(r#"{"workspaces": ["#), "{}", "vlt.json: EOF while parsing a list at line 1 column 16"; "truncated vlt.json")]
    #[test_case(Some(r#"{"workspaces": ["a"],}"#), "{}", "vlt.json: trailing comma at line 1 column 22"; "trailing comma")]
    #[test_case(Some(r#"{"workspaces": 1}"#), "{}", "vlt.json: `workspaces` must be a glob, a list of globs, or named groups of them"; "vlt.json type")]
    #[test_case(Some(r#"{"workspaces": {"apps": [1]}}"#), "{}", "vlt.json: `workspaces` must be a glob, a list of globs, or named groups of them"; "vlt.json group type")]
    #[test_case(None, r#"{"workspaces": {"apps": ["apps/*"]}}"#, "package.json: `workspaces` must be a glob, a list of globs, or `{ \"packages\": [...] }`. Named workspace groups belong in vlt.json"; "groups in package.json")]
    fn test_invalid_configuration(vlt_json: Option<&str>, package_json: &str, expected: &str) {
        let error = configured(vlt_json, package_json, Some(PNPM_WORKSPACE)).unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    fn catalogs(vlt_json: Option<&str>) -> Option<PnpmCatalogs> {
        let root = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(root.path()).unwrap();
        if let Some(vlt_json) = vlt_json {
            repo_root
                .join_component(WORKSPACE_CONFIGURATION_PATH)
                .create_with_contents(vlt_json)
                .unwrap();
        }
        read_catalogs(&repo_root)
    }

    #[test_case("lib", "catalog:", Some("^1.0.0"); "default catalog")]
    #[test_case("ui", "catalog:", Some("workspace:*"); "workspace protocol")]
    #[test_case("lib", "catalog:legacy", Some("^0.5.0"); "named catalog")]
    #[test_case("tool", "catalog:default", Some("^2.0.0"); "catalog named default")]
    #[test_case("lib", "catalog:default", Some("^1.0.0"); "defined by both")]
    #[test_case("ui", "catalog:legacy", None; "not in that catalog")]
    #[test_case("lib", "catalog:missing", None; "no such catalog")]
    #[test_case("lib", "^1.0.0", None; "not a catalog reference")]
    fn test_read_catalogs(name: &str, specifier: &str, expected: Option<&str>) {
        let catalogs = catalogs(Some(
            &json!({
                "workspaces": ["packages/*"],
                "catalog": {"lib": "^1.0.0", "ui": "workspace:*"},
                "catalogs": {
                    "legacy": {"lib": "^0.5.0"},
                    "default": {"lib": "^9.0.0", "tool": "^2.0.0"}
                }
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(catalogs.resolve(name, specifier), expected);
    }

    #[test_case(None; "no vlt.json")]
    #[test_case(Some(r#"{"workspaces": ["packages/*"]}"#); "no catalogs")]
    #[test_case(Some(r#"{"catalog": {}, "catalogs": {}}"#); "empty catalogs")]
    #[test_case(Some(r#"{"catalog": {"lib": 1}}"#); "wrong type")]
    #[test_case(Some(r#"{"catalog": {"lib": "^1.0.0"},}"#); "unreadable")]
    fn test_read_catalogs_without_any(vlt_json: Option<&str>) {
        assert!(catalogs(vlt_json).is_none());
    }

    #[test]
    fn test_detector() {
        let root = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(root.path()).unwrap();
        assert!(VltDetector::new(&repo_root).next().is_none());
        repo_root.join_component(LOCKFILE).create().unwrap();
        let mut detector = VltDetector::new(&repo_root);
        assert_eq!(detector.next().unwrap().unwrap(), PackageManager::Vlt);
        assert!(detector.next().is_none());
    }
}
