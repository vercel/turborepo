use std::{
    collections::{BTreeMap, HashMap},
    fs::OpenOptions,
    io::{self, ErrorKind, Read},
};

use serde::Deserialize;
use tracing::debug;
use turbopath::AbsoluteSystemPath;

use crate::{
    package_manager::{Error, javascript::JsPackageManager, pnpm, pnpm::PnpmCatalogs},
    repo_files::RepoFiles,
};

pub const LOCKFILE: &str = "vlt-lock.json";
/// vlt's project configuration. Besides `workspaces` it holds settings an
/// install depends on, such as registries, catalogs and graph modifiers.
pub const WORKSPACE_CONFIGURATION_PATH: &str = "vlt.json";
/// Upper bound for reading `vlt.json` / `package.json` during discovery.
const MAX_CONFIG_BYTES: usize = 10 * 1024 * 1024;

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
    type Item = Result<JsPackageManager, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.found {
            return None;
        }

        self.found = true;
        self.repo_root
            .join_component(LOCKFILE)
            .exists()
            .then_some(Ok(JsPackageManager::vlt()))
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
    read_with_limit(repo_root, file, MAX_CONFIG_BYTES)
}

fn read_with_limit(
    repo_root: &AbsoluteSystemPath,
    file: &str,
    limit: usize,
) -> Result<Option<String>, Error> {
    let path = repo_root.join_component(file);
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }

    let opened = match options.open(path.as_std_path()) {
        Ok(opened) => opened,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(invalid(file, "must be a regular file, not a symlink"));
        }
        Err(error) => {
            return Err(crate::package_manager::Error::Io {
                operation: "read_with_limit",
                source: error,
            });
        }
    };

    let metadata = opened
        .metadata()
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "read_with_limit",
            source,
        })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid(file, "must be a regular file, not a symlink"));
        }
    }
    if !metadata.is_file() {
        return Err(invalid(file, "must be a regular file"));
    }

    let mut bytes = Vec::new();
    opened
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "read_with_limit",
            source,
        })?;
    if bytes.len() > limit {
        return Err(invalid(
            file,
            format!("exceeds maximum configuration size of {limit} bytes"),
        ));
    }

    let contents = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "read_with_limit",
            source,
        })?;
    Ok(Some(contents))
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
    repo_files: &RepoFiles,
) -> Result<Option<ConfiguredWorkspaces>, Error> {
    get_configured_workspaces_with_pnpm(repo_root, repo_files).map(|(workspaces, _)| workspaces)
}

/// Reads vlt's workspace declaration, retaining the parsed pnpm workspace file
/// when vlt falls back to `pnpm-workspace.yaml`.
pub(crate) fn get_configured_workspaces_with_pnpm(
    repo_root: &AbsoluteSystemPath,
    _repo_files: &RepoFiles,
) -> Result<
    (
        Option<ConfiguredWorkspaces>,
        Option<pnpm::PnpmWorkspaceFile>,
    ),
    Error,
> {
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
        return Ok((
            Some(ConfiguredWorkspaces {
                globs,
                source: file,
            }),
            None,
        ));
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
        return Ok((
            Some(ConfiguredWorkspaces {
                globs,
                source: file,
            }),
            None,
        ));
    }

    let pnpm_file = pnpm::read_workspace_file(repo_root, pnpm::WORKSPACE_CONFIGURATION_PATH);
    let workspaces = pnpm_file
        .as_ref()
        .and_then(pnpm::PnpmWorkspaceFile::packages)
        .map(|globs| ConfiguredWorkspaces {
            globs,
            source: pnpm::WORKSPACE_CONFIGURATION_PATH,
        });
    Ok((workspaces, pnpm_file))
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
    let Catalogs { catalog, catalogs } = serde_json::from_str(&contents)
        .inspect_err(|e| debug!("unable to read catalogs of {file}: {e}"))
        .ok()?;
    if catalog.is_empty() && catalogs.is_empty() {
        return None;
    }
    // vlt keeps the unnamed `catalog` (`catalog:`) and a catalog named
    // `default` (`catalog:default`) as separate namespaces.
    Some(PnpmCatalogs {
        default: catalog,
        named: catalogs,
        alias_default_name: false,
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
        get_configured_workspaces(&repo_root, &RepoFiles::new())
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
    #[test_case("tool", "catalog:", None; "only in catalog named default")]
    #[test_case("lib", "catalog:legacy", Some("^0.5.0"); "named catalog")]
    #[test_case("tool", "catalog:default", Some("^2.0.0"); "catalog named default")]
    #[test_case("lib", "catalog:default", Some("^9.0.0"); "defined by both")]
    #[test_case("ui", "catalog:default", None; "only in unnamed catalog")]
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

    #[cfg(unix)]
    #[test]
    fn test_symlinked_vlt_json_is_rejected() {
        let root = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(root.path()).unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("external.json");
        std::fs::write(&target, r#"{"workspaces": ["packages/*"]}"#).unwrap();
        std::os::unix::fs::symlink(
            &target,
            repo_root
                .join_component(WORKSPACE_CONFIGURATION_PATH)
                .as_std_path(),
        )
        .unwrap();

        let err = get_configured_workspaces(&repo_root, &RepoFiles::new()).unwrap_err();
        assert!(
            err.to_string().contains("vlt.json"),
            "unexpected error: {err}"
        );
        assert!(read_catalogs(&repo_root).is_none());
    }

    #[test]
    fn test_oversized_vlt_json_is_rejected() {
        let root = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(root.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();

        let err = read_with_limit(&repo_root, WORKSPACE_CONFIGURATION_PATH, 8).unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeds maximum configuration size"),
            "unexpected error: {err}"
        );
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
        assert_eq!(detector.next().unwrap().unwrap(), JsPackageManager::vlt());
        assert!(detector.next().is_none());
    }
}
