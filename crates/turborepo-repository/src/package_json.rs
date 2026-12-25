use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use miette::Diagnostic;
use serde::Serialize;
use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES, RelativeUnixPathBuf};
use turborepo_lockfiles::BerryResolutionMap;
use turborepo_spanned::{ParseDiagnostic, Spanned};

pub use crate::relationships::DependencyKind;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Spanned<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<Spanned<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_engines: Option<Spanned<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optional_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_dependencies: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scripts: BTreeMap<String, Spanned<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolutions: Option<BerryResolutionMap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pnpm: Option<PnpmConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patched_dependencies: Option<BTreeMap<String, RelativeUnixPathBuf>>,
    // Unstructured fields kept for round trip capabilities
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PnpmConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patched_dependencies: Option<BTreeMap<String, RelativeUnixPathBuf>>,
    // Unstructured config options kept for round trip capabilities
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum Error {
    #[error("Unable to read package.json: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Unable to parse package.json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unable to parse package.json.")]
    #[diagnostic(code(package_json_parse_error))]
    Parse(#[related] Vec<ParseDiagnostic>),
}

/// Supplies workspace manifests after package discovery has located them.
/// Graph construction uses [`FileSystemPackageJsonLoader`] by default; callers
/// can inject another loader without replacing workspace discovery.
pub trait PackageJsonLoader: Send + Sync {
    fn load(&self, path: &AbsoluteSystemPath) -> Result<PackageJson, Error>;

    /// Load the manifest and return the contents it was parsed from.
    ///
    /// Loaders backed by memory can serialize the parsed manifest. The
    /// production filesystem loader overrides this to read the file once and
    /// preserve its original text.
    fn load_with_contents(
        &self,
        path: &AbsoluteSystemPath,
    ) -> Result<(PackageJson, String), Error> {
        let package_json = self.load(path)?;
        let contents = serde_json::to_string(&package_json)?;
        Ok((package_json, contents))
    }
}

impl<F> PackageJsonLoader for F
where
    F: Fn(&AbsoluteSystemPath) -> Result<PackageJson, Error> + Send + Sync,
{
    fn load(&self, path: &AbsoluteSystemPath) -> Result<PackageJson, Error> {
        self(path)
    }
}

/// The production manifest loader, preserving the usual filesystem behavior.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileSystemPackageJsonLoader;

impl PackageJsonLoader for FileSystemPackageJsonLoader {
    fn load(&self, path: &AbsoluteSystemPath) -> Result<PackageJson, Error> {
        PackageJson::load(path)
    }

    fn load_with_contents(
        &self,
        path: &AbsoluteSystemPath,
    ) -> Result<(PackageJson, String), Error> {
        tracing::trace!("loading package.json from {}", path);
        let contents = path
            .read_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| crate::package_json::Error::Io {
                operation: "load_with_contents",
                source,
            })?;
        let package_json = PackageJson::load_from_str(&contents, path.as_str())?;
        Ok((package_json, contents))
    }
}

impl PackageJson {
    pub fn load(path: &AbsoluteSystemPath) -> Result<PackageJson, Error> {
        tracing::trace!("loading package.json from {}", path);
        let contents = path
            .read_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| crate::package_json::Error::Io {
                operation: "load",
                source,
            })?;
        Self::load_from_str(&contents, path.as_str())
    }

    pub fn load_from_str(contents: &str, path: &str) -> Result<PackageJson, Error> {
        crate::manifest_parser::parse(contents, path)
    }

    // Utility method for easy construction of package.json during testing
    pub fn from_value(value: serde_json::Value) -> Result<PackageJson, Error> {
        let contents = serde_json::to_string(&value)?;
        let package_json: PackageJson = Self::load_from_str(&contents, "package.json")?;
        Ok(package_json)
    }

    pub fn all_dependencies(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        self.dependencies
            .iter()
            .flatten()
            .chain(self.dev_dependencies.iter().flatten())
            .chain(self.optional_dependencies.iter().flatten())
            .chain(self.peer_dependencies.iter().flatten())
    }

    pub fn dependencies_with_kind(
        &self,
    ) -> impl Iterator<Item = (&String, &String, DependencyKind)> + '_ {
        // npm lets an `optionalDependencies` entry override a same-named
        // `dependencies` entry (Yarn applies optional dependencies last for the
        // same reason), so the optional declaration is the effective one.
        // Consumers keep the first declaration of a name, so drop the shadowed
        // entry here instead of letting it win classification and resolution.
        let shadowed_by_optional = |name: &String| {
            self.optional_dependencies
                .as_ref()
                .is_some_and(|optional| optional.contains_key(name))
        };
        let normal = self
            .dependencies
            .iter()
            .flatten()
            .filter(move |entry| !shadowed_by_optional(entry.0))
            .map(|(name, version)| (name, version, DependencyKind::Production));
        let optional = self
            .optional_dependencies
            .iter()
            .flatten()
            .map(|(name, version)| (name, version, DependencyKind::Optional));
        let dev = self
            .dev_dependencies
            .iter()
            .flatten()
            .map(|(name, version)| (name, version, DependencyKind::Development));
        let peer = self
            .peer_dependencies
            .iter()
            .flatten()
            .map(|(name, version)| {
                (
                    name,
                    version,
                    DependencyKind::Peer {
                        optional: self.is_optional_peer_dependency(name),
                    },
                )
            });
        normal.chain(optional).chain(dev).chain(peer)
    }

    pub fn is_optional_peer_dependency(&self, name: &str) -> bool {
        self.other
            .get("peerDependenciesMeta")
            .and_then(|meta| meta.as_object())
            .and_then(|meta| meta.get(name))
            .and_then(|entry| entry.as_object())
            .and_then(|entry| entry.get("optional"))
            .and_then(|optional| optional.as_bool())
            .unwrap_or(false)
    }

    pub fn engines(&self) -> Option<HashMap<&str, &str>> {
        let engines = self.other.get("engines")?.as_object()?;
        Some(
            engines
                .iter()
                .filter_map(|(key, value)| {
                    let value = value.as_str()?;
                    Some((key.as_str(), value))
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    #[test_case(json!({"name": "foo", "random-field": true}) ; "additional fields kept during round trip")]
    #[test_case(json!({"name": "foo", "resolutions": {"foo": "1.0.0"}}) ; "berry resolutions")]
    #[test_case(json!({"name": "foo", "pnpm": {"patchedDependencies": {"some-pkg": "./patchfile"}, "another-field": 1}}) ; "pnpm")]
    #[test_case(json!({"name": "foo", "pnpm": {"another-field": 1}}) ; "pnpm without patches")]
    #[test_case(json!({"version": "1.2", "foo": "bar" }) ; "version")]
    #[test_case(json!({"packageManager": "npm@9", "foo": "bar"}) ; "package manager")]
    #[test_case(json!({"devEngines": {"runtime": {"name": "node", "version": "22.0.0"}, "packageManager": {"name": "pnpm", "version": "9.12.3", "onFail": "warn", "future": true}}, "foo": "bar"}) ; "dev engines")]
    #[test_case(json!({"dependencies": { "turbo": "latest" }, "foo": "bar"}) ; "dependencies")]
    #[test_case(json!({"devDependencies": { "turbo": "latest" }, "foo": "bar"}) ; "dev dependencies")]
    #[test_case(json!({"optionalDependencies": { "turbo": "latest" }, "foo": "bar"}) ; "optional dependencies")]
    #[test_case(json!({"peerDependencies": { "turbo": "latest" }, "foo": "bar"}) ; "peer dependencies")]
    #[test_case(json!({"peerDependenciesMeta": { "turbo": { "optional": true } }, "foo": "bar"}) ; "peer dependencies meta")]
    #[test_case(json!({"scripts": { "build": "turbo build" }, "foo": "bar"}) ; "scripts")]
    #[test_case(json!({"resolutions": { "turbo": "latest" }, "foo": "bar"}) ; "resolutions")]
    fn test_roundtrip(json: serde_json::Value) {
        let package_json: PackageJson = PackageJson::from_value(json.clone()).unwrap();
        let actual = serde_json::to_value(package_json).unwrap();
        assert_eq!(actual, json);
    }

    // Regression test for https://github.com/vercel/turborepo/issues/13197
    // Unterminated string literals used to panic inside biome during
    // deserialization instead of producing a parse error.
    #[test_case("{\"name\": \"\n}" ; "quote before newline")]
    #[test_case("{\"dependencies\": {\"turbo\": \"" ; "quote at eof")]
    fn test_unterminated_string_reports_parse_error(contents: &str) {
        assert!(PackageJson::load_from_str(contents, "package.json").is_err());
    }

    #[test]
    fn all_dependencies_prefers_dependencies_over_dev() {
        let json = json!({
            "name": "test",
            "dependencies": { "shared-pkg": "2.0.0" },
            "devDependencies": { "shared-pkg": "1.0.0", "dev-only": "1.0.0" }
        });
        let pkg: PackageJson = PackageJson::from_value(json).unwrap();
        // Simulate the first-occurrence-wins dedup used by Dependencies::new.
        let mut deduped = std::collections::BTreeMap::new();
        for (k, v) in pkg.all_dependencies() {
            deduped.entry(k.as_str()).or_insert(v.as_str());
        }
        // dependencies version must win over devDependencies
        assert_eq!(deduped.get("shared-pkg"), Some(&"2.0.0"));
        assert_eq!(deduped.get("dev-only"), Some(&"1.0.0"));
    }

    #[test]
    fn all_dependencies_iteration_order() {
        let json = json!({
            "name": "test",
            "dependencies": { "shared-pkg": "2.0.0" },
            "devDependencies": { "shared-pkg": "1.0.0" },
            "peerDependencies": { "shared-pkg": "*" }
        });
        let pkg: PackageJson = PackageJson::from_value(json).unwrap();
        let versions: Vec<_> = pkg
            .all_dependencies()
            .filter(|(k, _)| k.as_str() == "shared-pkg")
            .map(|(_, v)| v.as_str())
            .collect();
        // dependencies must come first, then devDependencies, then peer
        assert_eq!(versions, vec!["2.0.0", "1.0.0", "*"]);
    }

    #[test]
    fn dependencies_with_kind_assigns_dev_kind() {
        let json = json!({
            "name": "test",
            "dependencies": { "prod-pkg": "1.0.0", "shared-pkg": "2.0.0" },
            "optionalDependencies": { "optional-pkg": "1.0.0" },
            "devDependencies": { "dev-pkg": "1.0.0", "shared-pkg": "1.0.0" }
        });
        let pkg: PackageJson = PackageJson::from_value(json).unwrap();
        let mut kinds = std::collections::HashMap::new();
        for (name, _, kind) in pkg.dependencies_with_kind() {
            kinds.entry(name.as_str()).or_insert(kind);
        }
        assert_eq!(kinds.get("prod-pkg"), Some(&DependencyKind::Production));
        assert_eq!(kinds.get("optional-pkg"), Some(&DependencyKind::Optional));
        assert_eq!(kinds.get("dev-pkg"), Some(&DependencyKind::Development));
        assert_eq!(kinds.get("shared-pkg"), Some(&DependencyKind::Production));
    }
}
