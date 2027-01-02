use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use node_semver::{Range, Version};
use serde::Deserialize;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES, RelativeUnixPath, RelativeUnixPathBuf};

use super::npmrc;
use crate::{
    package_json::PackageJson,
    package_manager::{
        Error,
        javascript::{JsPackageManager, LockfileFormat},
    },
    repo_files::RepoFiles,
};

pub const LOCKFILE: &str = "pnpm-lock.yaml";
pub const WORKSPACE_CONFIGURATION_PATH: &str = "pnpm-workspace.yaml";

/// A representation of the pnpm versions have different treatment by turbo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PnpmVersion {
    Pnpm6,
    Pnpm7And8,
    Pnpm9,
}

pub struct PnpmDetector<'a> {
    found: bool,
    repo_root: &'a AbsoluteSystemPath,
}

impl<'a> PnpmDetector<'a> {
    pub fn new(repo_root: &'a AbsoluteSystemPath) -> Self {
        Self {
            repo_root,
            found: false,
        }
    }

    #[expect(clippy::expect_used, reason = "static semver ranges are valid")]
    pub fn detect_pnpm6_or_pnpm(version: &Version) -> Result<JsPackageManager, Error> {
        let pnpm6_constraint: Range = "<7.0.0".parse().expect("valid version");
        let pnpm9_constraint: Range = ">=9.0.0-alpha.0".parse().expect("valid version");
        if pnpm6_constraint.satisfies(version) {
            Ok(JsPackageManager::pnpm6())
        } else if pnpm9_constraint.satisfies(version) {
            Ok(JsPackageManager::pnpm9())
        } else {
            Ok(JsPackageManager::pnpm())
        }
    }
}

/// Detect the pnpm version from a `pnpm-lock.yaml` on disk.
pub fn detect_from_lockfile(repo_root: &AbsoluteSystemPath) -> Result<LockfileFormat, Error> {
    let lockfile_path = repo_root.join_component(LOCKFILE);
    let contents = lockfile_path
        .read()
        .map_err(|source| crate::package_manager::Error::Io {
            operation: "detect_from_lockfile",
            source,
        })?;
    Ok(detect_from_lockfile_contents(&contents))
}

pub(crate) fn detect_from_lockfile_contents(contents: &[u8]) -> LockfileFormat {
    #[derive(Deserialize)]
    struct PnpmLockfileHeader {
        #[serde(rename = "lockfileVersion")]
        lockfile_version: String,
    }

    let header: PnpmLockfileHeader =
        serde_yaml_ng::from_slice(contents).unwrap_or(PnpmLockfileHeader {
            lockfile_version: String::new(),
        });
    detect_pnpm_from_lockfile_version(&header.lockfile_version)
}

fn detect_pnpm_from_lockfile_version(version: &str) -> LockfileFormat {
    let major = version
        .trim_matches('\'')
        .trim_matches('"')
        .split('.')
        .next()
        .unwrap_or_default();
    match major {
        "9" => LockfileFormat::Pnpm(PnpmVersion::Pnpm9),
        "6" => LockfileFormat::Pnpm(PnpmVersion::Pnpm6),
        _ => LockfileFormat::Pnpm(PnpmVersion::Pnpm7And8),
    }
}

impl Iterator for PnpmDetector<'_> {
    type Item = Result<JsPackageManager, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.found {
            return None;
        }
        self.found = true;

        let pnpm_lockfile = self.repo_root.join_component(LOCKFILE);

        pnpm_lockfile.exists().then(|| Ok(JsPackageManager::pnpm()))
    }
}

pub(crate) fn prune_patches<R: AsRef<RelativeUnixPath>>(
    package_json: &PackageJson,
    patches: &[R],
    _repo_root: &AbsoluteSystemPath,
) -> PackageJson {
    let mut pruned_json = package_json.clone();
    let patches_set = patches.iter().map(|r| r.as_ref()).collect::<HashSet<_>>();

    if let Some(existing_patches) = pruned_json
        .pnpm
        .as_mut()
        .and_then(|config| config.patched_dependencies.as_mut())
    {
        existing_patches.retain(|_, patch_path| patches_set.contains(patch_path.as_ref()));
    }

    pruned_json
}

/// Prune `patchedDependencies` in a `pnpm-workspace.yaml` file in-place,
/// retaining only entries whose patch path is in `patches`.
pub fn prune_workspace_patches<R: AsRef<RelativeUnixPath>>(
    workspace_yaml_path: &AbsoluteSystemPath,
    patches: &[R],
) -> Result<(), std::io::Error> {
    if !workspace_yaml_path.exists() {
        return Ok(());
    }
    let contents = workspace_yaml_path.read_to_string_bounded(MAX_CONFIG_FILE_BYTES)?;
    let output = prune_workspace_patches_contents(&contents, patches)?;
    workspace_yaml_path.create_with_contents(output)?;
    Ok(())
}

pub fn prune_workspace_patches_contents<R: AsRef<RelativeUnixPath>>(
    contents: &str,
    patches: &[R],
) -> Result<String, std::io::Error> {
    let mut doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(contents)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let patches_set: HashSet<&RelativeUnixPath> = patches.iter().map(|r| r.as_ref()).collect();

    if let Some(mut patched_deps) = doc.get_mut("patchedDependencies") {
        if has_rules_section(patched_deps) {
            patched_deps = &mut patched_deps["rules"];
        }
        if let Some(mapping) = patched_deps.as_mapping_mut() {
            mapping.retain(|_key, val| {
                patch_path(val)
                    .and_then(|s| RelativeUnixPathBuf::new(s).ok())
                    .is_some_and(|p| patches_set.contains(p.as_ref()))
            });
        }
    }

    serde_yaml_ng::to_string(&doc)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub fn patch_paths_for_keys(
    workspace_yaml_path: &AbsoluteSystemPath,
    patch_keys: &[String],
) -> Result<Vec<RelativeUnixPathBuf>, std::io::Error> {
    if !workspace_yaml_path.exists() {
        return Ok(Vec::new());
    }

    let contents = workspace_yaml_path.read_to_string_bounded(MAX_CONFIG_FILE_BYTES)?;
    patch_paths_for_keys_in_contents(Some(&contents), patch_keys)
}

pub fn patch_paths_for_keys_in_contents(
    contents: Option<&str>,
    patch_keys: &[String],
) -> Result<Vec<RelativeUnixPathBuf>, std::io::Error> {
    let Some(contents) = contents else {
        return Ok(Vec::new());
    };
    let patch_keys: HashSet<&str> = patch_keys.iter().map(String::as_str).collect();
    let workspace: PnpmWorkspace = serde_yaml_ng::from_str(contents)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    Ok(workspace
        .patched_dependencies
        .into_iter()
        .filter_map(|(key, path)| patch_keys.contains(key.as_str()).then_some(path))
        .collect())
}

pub fn link_workspace_packages(
    pnpm_version: PnpmVersion,
    repo_root: &AbsoluteSystemPath,
    repo_files: &RepoFiles,
) -> bool {
    link_workspace_packages_from_path(
        pnpm_version,
        repo_root,
        WORKSPACE_CONFIGURATION_PATH,
        repo_files,
    )
}

pub fn link_workspace_packages_from_path(
    pnpm_version: PnpmVersion,
    repo_root: &AbsoluteSystemPath,
    workspace_configuration_path: &'static str,
    _repo_files: &RepoFiles,
) -> bool {
    let workspace = matches!(pnpm_version, PnpmVersion::Pnpm9)
        .then(|| read_workspace_file(repo_root, workspace_configuration_path))
        .flatten();
    link_workspace_packages_resolved(pnpm_version, repo_root, workspace.as_ref())
}

pub(crate) fn link_workspace_packages_resolved(
    pnpm_version: PnpmVersion,
    repo_root: &AbsoluteSystemPath,
    workspace: Option<&PnpmWorkspaceFile>,
) -> bool {
    let npmrc_config = npmrc::NpmRc::from_file(repo_root)
        .inspect_err(|e| debug!("unable to read npmrc: {e}"))
        .unwrap_or_default();
    let workspace_config = matches!(pnpm_version, PnpmVersion::Pnpm9)
        .then(|| workspace.and_then(PnpmWorkspaceFile::link_workspace_packages))
        .flatten();
    workspace_config
        .or(npmrc_config.link_workspace_packages)
        // The default for pnpm 9 is false if not explicitly set
        // All previous versions had a default of true
        .unwrap_or(match pnpm_version {
            PnpmVersion::Pnpm6 | PnpmVersion::Pnpm7And8 => true,
            PnpmVersion::Pnpm9 => false,
        })
}

pub fn get_configured_workspace_globs(
    repo_root: &AbsoluteSystemPath,
    repo_files: &RepoFiles,
) -> Option<Vec<String>> {
    get_configured_workspace_globs_from_path(repo_root, WORKSPACE_CONFIGURATION_PATH, repo_files)
}

pub fn get_configured_workspace_globs_from_path(
    repo_root: &AbsoluteSystemPath,
    workspace_configuration_path: &'static str,
    _repo_files: &RepoFiles,
) -> Option<Vec<String>> {
    read_workspace_file(repo_root, workspace_configuration_path)?.packages()
}

pub fn get_default_exclusions() -> &'static [&'static str] {
    ["**/node_modules/**", "**/bower_components/**"].as_slice()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PnpmWorkspace {
    pub packages: Vec<String>,
    link_workspace_packages: Option<LinkWorkspacePackages>,
    #[serde(default, deserialize_with = "deserialize_patched_dependencies")]
    patched_dependencies: BTreeMap<String, RelativeUnixPathBuf>,
    /// Default catalog (`catalog:` protocol resolves to these)
    #[serde(default, deserialize_with = "deserialize_catalog")]
    pub catalog: HashMap<String, String>,
    /// Named catalogs (`catalog:<name>` protocol resolves to these)
    #[serde(default, deserialize_with = "deserialize_catalogs")]
    pub catalogs: HashMap<String, HashMap<String, String>>,
}

/// pnpm 12 lets the default catalog carry its settings beside its entries, as
/// in `catalog: { unused: prune, entries: { zod: ^4.0.0 } }`. Without `entries`
/// every key is a package, `unused` included, which is how pnpm reads it.
/// pnpm treats a null `catalog` as if the field is absent.
fn deserialize_catalog<'de, D>(deserializer: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    let mapping = match value {
        serde_yaml_ng::Value::Mapping(mapping) => mapping,
        serde_yaml_ng::Value::Null => return Ok(HashMap::new()),
        _ => {
            return Err(serde::de::Error::custom(
                "catalog must be a map of package versions",
            ));
        }
    };

    let entries = match mapping.get("entries") {
        Some(serde_yaml_ng::Value::Mapping(entries)) => entries,
        _ => &mapping,
    };

    let mut catalog = HashMap::with_capacity(entries.len());
    for (name, version) in entries {
        catalog.insert(
            catalog_scalar(name).map_err(serde::de::Error::custom)?,
            catalog_scalar(version).map_err(serde::de::Error::custom)?,
        );
    }
    Ok(catalog)
}

/// Read the `catalogs` field of `pnpm-workspace.yaml`. pnpm treats a null value
/// as if the field is absent.
fn deserialize_catalogs<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, HashMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// A YAML scalar as its text, so an unquoted `123:` package name or `zod: 19`
/// version range reads the way pnpm reads it.
fn catalog_scalar(value: &serde_yaml_ng::Value) -> Result<String, &'static str> {
    match value {
        serde_yaml_ng::Value::String(text) => Ok(text.clone()),
        serde_yaml_ng::Value::Number(number) => Ok(number.to_string()),
        serde_yaml_ng::Value::Bool(flag) => Ok(flag.to_string()),
        _ => Err("catalog entries must be strings"),
    }
}

/// Read the `patchedDependencies` field of `pnpm-workspace.yaml`.
///
/// pnpm 12.30 lets an entry carry metadata beside its patch file, as in
/// `foo@1.0.0: { path: patches/foo.patch, fixes: [...] }`, and lets the entries
/// sit under `rules` beside an `unused` policy. Without `rules` every key is an
/// entry, `unused` included, which is how pnpm reads it. An entry with no
/// value is skipped, as pnpm skips an empty `rules:` or `unused:`.
fn deserialize_patched_dependencies<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, RelativeUnixPathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "a patch file path or a map with a `path`")]
    enum Patch {
        Path(RelativeUnixPathBuf),
        Detailed { path: RelativeUnixPathBuf },
    }

    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    let entries = if has_rules_section(&value) {
        &value["rules"]
    } else {
        &value
    };
    let entries = match entries {
        serde_yaml_ng::Value::Mapping(entries) => entries,
        serde_yaml_ng::Value::Null => return Ok(BTreeMap::new()),
        _ => {
            return Err(serde::de::Error::custom(
                "patchedDependencies must be a map of patches",
            ));
        }
    };

    let mut patches = BTreeMap::new();
    for (selector, patch) in entries {
        if patch.is_null() {
            continue;
        }
        let selector = catalog_scalar(selector).map_err(serde::de::Error::custom)?;
        let (Patch::Path(path) | Patch::Detailed { path }) =
            Patch::deserialize(patch).map_err(|err| {
                serde::de::Error::custom(format!("patchedDependencies.{selector}: {err}"))
            })?;
        patches.insert(selector, path);
    }
    Ok(patches)
}

/// Whether `patchedDependencies` keeps its entries under `rules`. As in pnpm,
/// `rules` is the section only when every value in it is a patch, so a package
/// named `rules` with `fixes` stays an entry.
fn has_rules_section(patched_dependencies: &serde_yaml_ng::Value) -> bool {
    patched_dependencies
        .get("rules")
        .and_then(serde_yaml_ng::Value::as_mapping)
        .is_some_and(|rules| rules.values().all(|patch| patch_path(patch).is_some()))
}

/// The patch file of a `patchedDependencies` entry, written as a path or as a
/// map with a `path`.
fn patch_path(patch: &serde_yaml_ng::Value) -> Option<&str> {
    patch.get("path").unwrap_or(patch).as_str()
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LinkWorkspacePackages {
    Bool(bool),
    Str(String),
}

/// A parsed `pnpm-workspace.yaml` and the file it came from.
#[derive(Debug, Clone)]
pub struct PnpmWorkspaceFile {
    path: &'static str,
    workspace: Arc<PnpmWorkspace>,
}

impl PnpmWorkspaceFile {
    pub(crate) fn read(repo_root: &AbsoluteSystemPath, path: &'static str) -> Result<Self, Error> {
        let workspace_yaml_path = repo_root.join_component(path);
        let workspace_yaml = workspace_yaml_path
            .read_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "read",
                source,
            })?;
        let workspace = serde_yaml_ng::from_str(&workspace_yaml)?;
        Ok(Self {
            path,
            workspace: Arc::new(workspace),
        })
    }

    pub(crate) fn path(&self) -> &'static str {
        self.path
    }

    pub(crate) fn packages(&self) -> Option<Vec<String>> {
        if self.workspace.packages.is_empty() {
            None
        } else {
            Some(self.workspace.packages.clone())
        }
    }

    pub(crate) fn link_workspace_packages(&self) -> Option<bool> {
        self.workspace.link_workspace_packages()
    }

    pub(crate) fn catalogs(&self) -> Option<PnpmCatalogs> {
        if self.workspace.catalog.is_empty() && self.workspace.catalogs.is_empty() {
            return None;
        }
        Some(PnpmCatalogs {
            default: self.workspace.catalog.clone(),
            named: self.workspace.catalogs.clone(),
            alias_default_name: true,
        })
    }
}

pub(crate) fn read_workspace_file(
    repo_root: &AbsoluteSystemPath,
    path: &'static str,
) -> Option<PnpmWorkspaceFile> {
    PnpmWorkspaceFile::read(repo_root, path)
        .inspect_err(|e| debug!("unable to read {path}: {e}"))
        .ok()
}

impl PnpmWorkspace {
    fn link_workspace_packages(&self) -> Option<bool> {
        let config = self.link_workspace_packages.as_ref()?;
        match config {
            LinkWorkspacePackages::Bool(value) => Some(*value),
            LinkWorkspacePackages::Str(value) => Some(value == "deep"),
        }
    }
}

/// Read catalog definitions from pnpm-workspace.yaml. Returns `None` if the
/// file doesn't exist or can't be parsed (non-fatal).
pub fn read_catalogs(
    repo_root: &AbsoluteSystemPath,
    repo_files: &RepoFiles,
) -> Option<PnpmCatalogs> {
    read_catalogs_from_path(repo_root, WORKSPACE_CONFIGURATION_PATH, repo_files)
}

pub fn read_catalogs_from_path(
    repo_root: &AbsoluteSystemPath,
    workspace_configuration_path: &'static str,
    _repo_files: &RepoFiles,
) -> Option<PnpmCatalogs> {
    read_workspace_file(repo_root, workspace_configuration_path)?.catalogs()
}

/// Resolved catalog definitions from `pnpm-workspace.yaml` or `vlt.json`.
#[derive(Debug, Default)]
pub struct PnpmCatalogs {
    pub default: HashMap<String, String>,
    pub named: HashMap<String, HashMap<String, String>>,
    /// Whether `catalog:default` aliases the unnamed `default` catalog.
    /// pnpm treats `catalog:` and `catalog:default` as aliases; vlt treats
    /// `catalog` and `catalogs.default` as separate namespaces.
    pub alias_default_name: bool,
}

impl PnpmCatalogs {
    /// Resolve a `catalog:` or `catalog:<name>` specifier to the actual
    /// version string. Returns `None` if the specifier is not a catalog
    /// reference or the package isn't found in the catalog.
    pub fn resolve<'a>(&'a self, name: &str, specifier: &str) -> Option<&'a str> {
        let catalog_name = specifier.strip_prefix("catalog:")?;
        let catalog_map =
            if catalog_name.is_empty() || (self.alias_default_name && catalog_name == "default") {
                Some(&self.default)
            } else {
                self.named.get(catalog_name)
            };
        catalog_map.and_then(|m| m.get(name).map(|s| s.as_str()))
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;

    use serde_json::json;
    use test_case::test_case;
    use turbopath::RelativeUnixPathBuf;

    use super::*;

    #[test]
    fn test_patch_pruning() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        let package_json: PackageJson = PackageJson::from_value(json!({
            "name": "pnpm-patches",
            "pnpm": {
                "patchedDependencies": {
                    "foo@1.0.0": "patches/foo@1.0.0.patch",
                    "bar@1.2.3": "patches/bar@1.2.3.patch",
                }
            }
        }))
        .unwrap();
        let patches = vec![RelativeUnixPathBuf::new("patches/foo@1.0.0.patch").unwrap()];
        let pruned = prune_patches(&package_json, &patches, repo_root);
        assert_eq!(
            pruned
                .pnpm
                .as_ref()
                .and_then(|c| c.patched_dependencies.as_ref()),
            Some(
                [("foo@1.0.0", "patches/foo@1.0.0.patch")]
                    .iter()
                    .map(|(k, v)| (k.to_string(), RelativeUnixPathBuf::new(*v).unwrap()))
                    .collect::<BTreeMap<_, _>>()
            )
            .as_ref()
        );
    }

    #[test]
    fn test_workspace_patches_not_migrated_to_package_json() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();

        let package_json = PackageJson::from_value(json!({
            "name": "pnpm-patches",
        }))
        .unwrap();

        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(
                "packages:\n  - \"packages/*\"\npatchedDependencies:\n  foo@1.0.0: \
                 patches/foo@1.0.0.patch\n  bar: patches/bar.patch\n",
            )
            .unwrap();
        let patches = vec![RelativeUnixPathBuf::new("patches/foo@1.0.0.patch").unwrap()];
        let pruned = prune_patches(&package_json, &patches, repo_root);
        assert_eq!(
            pruned
                .pnpm
                .as_ref()
                .and_then(|c| c.patched_dependencies.as_ref()),
            None,
        );
    }

    #[test]
    fn test_prune_workspace_yaml_patches() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        let ws_path = repo_root.join_component(WORKSPACE_CONFIGURATION_PATH);
        ws_path
            .create_with_contents(
                "packages:\n  - \"packages/*\"\npatchedDependencies:\n  foo@1.0.0: \
                 patches/foo@1.0.0.patch\n  bar@2.0.0: patches/bar@2.0.0.patch\n",
            )
            .unwrap();

        let patches = vec![RelativeUnixPathBuf::new("patches/foo@1.0.0.patch").unwrap()];
        prune_workspace_patches(&ws_path, &patches).unwrap();

        let result: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&ws_path.read_to_string().unwrap()).unwrap();
        let patched = result["patchedDependencies"].as_mapping().unwrap();
        assert_eq!(patched.len(), 1);
        assert_eq!(
            patched
                .get(serde_yaml_ng::Value::String("foo@1.0.0".into()))
                .and_then(|v| v.as_str()),
            Some("patches/foo@1.0.0.patch"),
        );
    }

    #[test_case("6.0.0", JsPackageManager::pnpm6())]
    #[test_case("7.0.0", JsPackageManager::pnpm())]
    #[test_case("8.0.0", JsPackageManager::pnpm())]
    #[test_case("9.0.0", JsPackageManager::pnpm9())]
    #[test_case("9.0.0-alpha.0", JsPackageManager::pnpm9())]
    fn test_version_detection(version: &str, expected: JsPackageManager) {
        let version = Version::parse(version).unwrap();
        assert_eq!(
            PnpmDetector::detect_pnpm6_or_pnpm(&version).unwrap(),
            expected
        );
    }

    #[test]
    fn test_workspace_parsing() {
        let config: PnpmWorkspace =
            serde_yaml_ng::from_str("linkWorkspacePackages: true\npackages:\n  - \"apps/*\"\n")
                .unwrap();
        assert_eq!(config.link_workspace_packages(), Some(true));
        assert_eq!(config.packages, vec!["apps/*".to_string()]);
    }

    #[test_case(PnpmVersion::Pnpm6, None, true)]
    #[test_case(PnpmVersion::Pnpm7And8, None, true)]
    #[test_case(PnpmVersion::Pnpm7And8, Some(false), false)]
    #[test_case(PnpmVersion::Pnpm7And8, Some(true), true)]
    #[test_case(PnpmVersion::Pnpm9, None, false)]
    #[test_case(PnpmVersion::Pnpm9, Some(true), true)]
    #[test_case(PnpmVersion::Pnpm9, Some(false), false)]
    fn test_link_workspace_packages(version: PnpmVersion, enabled: Option<bool>, expected: bool) {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        if let Some(enabled) = enabled {
            repo_root
                .join_component(npmrc::NPMRC_FILENAME)
                .create_with_contents(format!("link-workspace-packages={enabled}"))
                .unwrap();
        }
        let actual = link_workspace_packages(version, repo_root, &RepoFiles::new());
        assert_eq!(actual, expected);
    }

    #[test_case(PnpmVersion::Pnpm6, None, true)]
    #[test_case(PnpmVersion::Pnpm7And8, None, true)]
    #[test_case(PnpmVersion::Pnpm7And8, Some(false), true)]
    #[test_case(PnpmVersion::Pnpm7And8, Some(true), true)]
    #[test_case(PnpmVersion::Pnpm9, None, false)]
    #[test_case(PnpmVersion::Pnpm9, Some(true), true)]
    #[test_case(PnpmVersion::Pnpm9, Some(false), false)]
    fn test_link_workspace_packages_via_workspace(
        version: PnpmVersion,
        enabled: Option<bool>,
        expected: bool,
    ) {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        if let Some(enabled) = enabled {
            repo_root
                .join_component(WORKSPACE_CONFIGURATION_PATH)
                .create_with_contents(format!(
                    "linkWorkspacePackages: {enabled}\npackages:\n  - \"apps/*\"\n"
                ))
                .unwrap();
        }
        let actual = link_workspace_packages(version, repo_root, &RepoFiles::new());
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_workspace_yaml_wins_over_npmrc() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents("linkWorkspacePackages: true\npackages:\n  - \"apps/*\"\n")
            .unwrap();
        repo_root
            .join_component(npmrc::NPMRC_FILENAME)
            .create_with_contents("link-workspace-packages=false")
            .unwrap();
        let actual = link_workspace_packages(PnpmVersion::Pnpm9, repo_root, &RepoFiles::new());
        assert!(actual);
    }

    #[test]
    fn test_workspace_yaml_supports_deep() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents("linkWorkspacePackages: deep\npackages:\n  - \"apps/*\"\n")
            .unwrap();
        let actual = link_workspace_packages(PnpmVersion::Pnpm9, repo_root, &RepoFiles::new());
        assert!(actual, "deep should be treated as true");
    }

    #[test]
    fn test_workspace_parses_catalogs() {
        let yaml = r#"
packages:
  - "packages/*"
catalog:
  react: "^18.2.0"
  pkg-a: "workspace:*"
catalogs:
  internal:
    pkg-b: "workspace:*"
    pkg-c: "workspace:^"
"#;
        let config: PnpmWorkspace = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(config.catalog.get("react").unwrap(), "^18.2.0");
        assert_eq!(config.catalog.get("pkg-a").unwrap(), "workspace:*");
        let internal = config.catalogs.get("internal").unwrap();
        assert_eq!(internal.get("pkg-b").unwrap(), "workspace:*");
        assert_eq!(internal.get("pkg-c").unwrap(), "workspace:^");
    }

    #[test]
    fn test_workspace_parses_without_catalogs() {
        let yaml = "packages:\n  - \"packages/*\"\n";
        let config: PnpmWorkspace = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(config.catalog.is_empty());
        assert!(config.catalogs.is_empty());
    }

    #[test_case("catalog:" ; "bare catalog")]
    #[test_case("catalog: null" ; "null catalog")]
    #[test_case("catalog: ~" ; "tilde catalog")]
    #[test_case("catalogs:" ; "bare catalogs")]
    #[test_case("catalogs: null" ; "null catalogs")]
    #[test_case("catalogs: ~" ; "tilde catalogs")]
    fn test_workspace_globs_with_empty_catalogs(field: &str) {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(format!("packages:\n  - \"packages/*\"\n{field}\n"))
            .unwrap();
        let repo_files = RepoFiles::new();
        assert_eq!(
            get_configured_workspace_globs(repo_root, &repo_files),
            Some(vec!["packages/*".to_string()])
        );
        assert!(read_catalogs(repo_root, &repo_files).is_none());
    }

    #[test_case("catalog: react" ; "scalar catalog")]
    #[test_case("catalog:\n  - react" ; "list catalog")]
    #[test_case("catalog:\n  react:" ; "catalog entry without a version")]
    #[test_case("catalogs:\n  - react" ; "list catalogs")]
    fn test_workspace_rejects_malformed_catalogs(field: &str) {
        let yaml = format!("packages:\n  - \"packages/*\"\n{field}\n");
        assert!(serde_yaml_ng::from_str::<PnpmWorkspace>(&yaml).is_err());
    }

    #[test]
    fn test_pnpm_catalogs_resolve_default() {
        let catalogs = PnpmCatalogs {
            default: [("react".to_string(), "^18.2.0".to_string())]
                .into_iter()
                .collect(),
            named: HashMap::new(),
            alias_default_name: true,
        };
        assert_eq!(catalogs.resolve("react", "catalog:"), Some("^18.2.0"));
        assert_eq!(
            catalogs.resolve("react", "catalog:default"),
            Some("^18.2.0")
        );
        assert_eq!(catalogs.resolve("unknown", "catalog:"), None);
    }

    #[test]
    fn test_pnpm_catalogs_resolve_named() {
        let catalogs = PnpmCatalogs {
            default: HashMap::new(),
            named: [(
                "internal".to_string(),
                [("pkg-b".to_string(), "workspace:*".to_string())]
                    .into_iter()
                    .collect(),
            )]
            .into_iter()
            .collect(),
            alias_default_name: true,
        };
        assert_eq!(
            catalogs.resolve("pkg-b", "catalog:internal"),
            Some("workspace:*")
        );
        assert_eq!(catalogs.resolve("pkg-b", "catalog:nonexistent"), None);
        assert_eq!(catalogs.resolve("unknown", "catalog:internal"), None);
    }

    #[test]
    fn test_pnpm_catalogs_non_catalog_specifier() {
        let catalogs = PnpmCatalogs {
            default: [("react".to_string(), "^18.2.0".to_string())]
                .into_iter()
                .collect(),
            named: HashMap::new(),
            alias_default_name: true,
        };
        assert_eq!(catalogs.resolve("react", "^18.2.0"), None);
        assert_eq!(catalogs.resolve("react", "workspace:*"), None);
    }

    #[test]
    fn test_read_catalogs_from_file() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(
                "packages:\n  - \"packages/*\"\ncatalog:\n  react: \"^18.2.0\"\ncatalogs:\n  \
                 internal:\n    pkg-b: \"workspace:*\"\n",
            )
            .unwrap();
        let catalogs = read_catalogs(repo_root, &RepoFiles::new()).expect("should read catalogs");
        assert_eq!(catalogs.resolve("react", "catalog:"), Some("^18.2.0"));
        assert_eq!(
            catalogs.resolve("pkg-b", "catalog:internal"),
            Some("workspace:*")
        );
    }

    #[test]
    fn test_read_catalogs_no_catalogs() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents("packages:\n  - \"packages/*\"\n")
            .unwrap();
        assert!(read_catalogs(repo_root, &RepoFiles::new()).is_none());
    }

    const PNPM_12_WORKSPACE: &str =
        "packages:\n  - \"apps/*\"\ncatalog:\n  unused: prune\n  entries:\n    zod: \"^4.0.0\"\n";

    #[test]
    fn test_workspace_globs_with_catalog_entries() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(PNPM_12_WORKSPACE)
            .unwrap();
        assert_eq!(
            get_configured_workspace_globs(repo_root, &RepoFiles::new()),
            Some(vec!["apps/*".to_string()])
        );
    }

    #[test]
    fn test_read_catalogs_with_catalog_entries() {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        repo_root
            .join_component(WORKSPACE_CONFIGURATION_PATH)
            .create_with_contents(PNPM_12_WORKSPACE)
            .unwrap();
        let catalogs = read_catalogs(repo_root, &RepoFiles::new()).expect("should read catalogs");
        assert_eq!(catalogs.resolve("zod", "catalog:"), Some("^4.0.0"));
        assert_eq!(catalogs.resolve("unused", "catalog:"), None);
    }

    #[test]
    fn test_workspace_parses_unquoted_catalog_scalars() {
        let yaml = "packages:\n  - \"apps/*\"\ncatalog:\n  123: \"workspace:*\"\n  zod: 19\n";
        let config: PnpmWorkspace = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(config.catalog.get("123").unwrap(), "workspace:*");
        assert_eq!(config.catalog.get("zod").unwrap(), "19");
    }

    /// pnpm 12.30 lets a patch entry carry `fixes` and `unused` beside its
    /// `path`, and lets the entries sit under `rules` beside an `unused`
    /// policy.
    const PNPM_12_DETAILED_PATCHES: &str = "patchedDependencies:\n  foo@1.0.0:\n    path: \
                                            patches/foo.patch\n    fixes:\n      - \
                                            GHSA-xxxx-yyyy-zzzz\n  bar: patches/bar.patch\n";
    const PNPM_12_PATCH_RULES: &str = "patchedDependencies:\n  unused: warn\n  rules:\n    \
                                       foo@1.0.0:\n      path: patches/foo.patch\n      unused: \
                                       error\n    bar: patches/bar.patch\n";

    #[test_case(PNPM_12_DETAILED_PATCHES ; "detailed entry")]
    #[test_case(PNPM_12_PATCH_RULES ; "rules section")]
    fn test_workspace_reads_pnpm_12_patches(patched_dependencies: &str) {
        let tmpdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmpdir.path()).unwrap();
        let ws_path = repo_root.join_component(WORKSPACE_CONFIGURATION_PATH);
        ws_path
            .create_with_contents(format!("packages:\n  - \"apps/*\"\n{patched_dependencies}"))
            .unwrap();
        assert_eq!(
            get_configured_workspace_globs(repo_root, &RepoFiles::new()),
            Some(vec!["apps/*".to_string()])
        );
        let keys = ["foo@1.0.0", "bar", "unused"].map(String::from);
        assert_eq!(
            patch_paths_for_keys(&ws_path, &keys).unwrap(),
            vec![
                RelativeUnixPathBuf::new("patches/bar.patch").unwrap(),
                RelativeUnixPathBuf::new("patches/foo.patch").unwrap(),
            ]
        );
    }

    #[test_case(
        PNPM_12_DETAILED_PATCHES,
        "patchedDependencies:\n  foo@1.0.0:\n    path: patches/foo.patch\n    fixes:\n      - \
         GHSA-xxxx-yyyy-zzzz\n"
        ; "detailed entry"
    )]
    #[test_case(
        PNPM_12_PATCH_RULES,
        "patchedDependencies:\n  unused: warn\n  rules:\n    foo@1.0.0:\n      path: \
         patches/foo.patch\n      unused: error\n"
        ; "rules section"
    )]
    fn test_prune_workspace_yaml_pnpm_12_patches(patched_dependencies: &str, expected: &str) {
        let patches = [RelativeUnixPathBuf::new("patches/foo.patch").unwrap()];
        let pruned = prune_workspace_patches_contents(patched_dependencies, &patches).unwrap();
        assert_eq!(
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&pruned).unwrap(),
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>(expected).unwrap(),
        );
    }

    #[test]
    fn test_workspace_parses_bare_patched_dependencies() {
        let yaml = "packages:\n  - \"apps/*\"\npatchedDependencies:\n";
        let config: PnpmWorkspace = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(config.patched_dependencies.is_empty());
    }

    #[test]
    fn test_workspace_patch_error_names_the_entry() {
        let yaml = "packages:\n  - \"apps/*\"\npatchedDependencies:\n  foo@1.0.0: 123\n";
        let err = serde_yaml_ng::from_str::<PnpmWorkspace>(yaml).unwrap_err();
        assert!(
            err.to_string().contains("patchedDependencies.foo@1.0.0: "),
            "{err}"
        );
    }

    #[test]
    fn test_workspace_keeps_a_package_named_rules() {
        let patched_dependencies = "patchedDependencies:\n  rules:\n    path: \
                                    patches/rules.patch\n    fixes:\n      - \
                                    GHSA-xxxx-yyyy-zzzz\n  bar: patches/bar.patch\n";
        let yaml = format!("packages:\n  - \"apps/*\"\n{patched_dependencies}");
        let config: PnpmWorkspace = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(
            config.patched_dependencies,
            BTreeMap::from([
                (
                    "bar".to_string(),
                    RelativeUnixPathBuf::new("patches/bar.patch").unwrap()
                ),
                (
                    "rules".to_string(),
                    RelativeUnixPathBuf::new("patches/rules.patch").unwrap()
                ),
            ])
        );

        let patches = [RelativeUnixPathBuf::new("patches/rules.patch").unwrap()];
        let pruned = prune_workspace_patches_contents(patched_dependencies, &patches).unwrap();
        assert_eq!(
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&pruned).unwrap(),
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>(
                "patchedDependencies:\n  rules:\n    path: patches/rules.patch\n    fixes:\n      \
                 - GHSA-xxxx-yyyy-zzzz\n"
            )
            .unwrap(),
        );
    }

    #[test]
    fn test_workspace_parses_bare_rules_and_unquoted_patch_selectors() {
        let yaml =
            "packages:\n  - \"apps/*\"\npatchedDependencies:\n  rules:\n  123: patches/123.patch\n";
        let config: PnpmWorkspace = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(
            config.patched_dependencies,
            BTreeMap::from([(
                "123".to_string(),
                RelativeUnixPathBuf::new("patches/123.patch").unwrap()
            )])
        );
    }
}
